//! rav2d 0.4.4 resolves only the two identifiers in §5.7. Expand the
//! selected defaults in its private copy, never in the assembled records.

use super::DecodeError;
use crate::{assembly::Av2CodedFrame, frame::Av2MultiFrameHeader, seq::Av2TileLayout};
use wire_codec::{BitWrite, MsbBitWriter};

#[cfg(feature = "decode")]
use {
    super::projection::{copy_to, write_dimensions},
    crate::{
        errors::Av2CodecError,
        frame::Av2SegmentSource,
        obu::Av2Obu,
        seq::{Av2ChromaFormat, Av2Segment, Av2SequenceHeader},
    },
    wire_codec::{BitRead, MsbBitReader},
};

pub(super) fn selected(frame: &Av2CodedFrame) -> Option<&Av2MultiFrameHeader> {
    frame.config().multi_frame()?.multi_frame_header()
}

/// §5.18.4.1. A size coded in the frame (including found_ref) wins.
pub(super) fn inherited_size(frame: &Av2CodedFrame) -> Option<(u32, u32)> {
    let info = frame.info();
    let seq = frame.config().syntax();
    let mfh = selected(frame)?;
    if info.frame_size_override_flag != Some(false) || mfh.frame_size.is_none() {
        return None;
    }
    info.coded_size(seq, Some(mfh))
        .filter(|&s| s != (seq.prefix.max_frame_width(), seq.prefix.max_frame_height()))
}

/// §5.18.7.4 recalculates inherited uniform boundaries at the frame size.
/// rav2d instead copies the starts at sequence maxima. A later frame may
/// choose different dimensions, so make a split grid local from the first
/// picture. A resized still also changes the sequence tile syntax itself.
pub(super) fn local_tiles(frame: &Av2CodedFrame) -> Result<bool, DecodeError> {
    let seq = frame.config().syntax();
    if seq.prefix.single_picture_header_flag {
        return Ok(seq.sequence_tile_config.is_some() && inherited_size(frame).is_some());
    }
    Ok(seq.has_sequence_tile_splits()?)
}

fn frame_layout(
    frame: &Av2CodedFrame,
    mut output: Option<&mut MsbBitWriter>,
) -> Result<(), DecodeError> {
    let seq = frame.config().syntax();
    let info = frame.info();
    let tiles = info
        .tile_info
        .as_ref()
        .ok_or(DecodeError::InconsistentPicture)?;
    let size = info
        .coded_size(seq, selected(frame))
        .ok_or(DecodeError::MissingReference)?;
    let intra = info.prediction.is_none();
    // rav2d forms uniform starts from whole sequence superblocks only.
    // Use explicit frame widths for a last partial block that starts a
    // tile of its own, or for a nonuniform layout.
    let sb = seq.sequence_partition_config.superblock_size();
    let whole = |length: u32| (length.next_multiple_of(8) / sb).max(1);
    let grid = tiles.grid();
    if seq
        .sequence_tile_config
        .as_ref()
        .is_some_and(|cfg| matches!(cfg.layout, Av2TileLayout::Uniform(_)))
        && u32::from(grid.columns()) <= whole(size.0)
        && u32::from(grid.rows()) <= whole(size.1)
        && let Some(flags) = tiles.uniform_increments(seq, size, intra)?
    {
        if let Some(out) = output {
            out.write_bit(true); // uniform_tile_spacing_flag
            for flag in flags {
                out.write_bit(flag);
            }
        }
        return Ok(());
    }
    if let Some(out) = output.as_mut() {
        out.write_bit(false);
    }
    if !tiles.explicit_sizes(seq, size, frame.header().obu_type, intra, |n, value| {
        if let Some(out) = output.as_mut() {
            out.write_ns(n, value)?;
        }
        Ok(())
    })? {
        return Err(DecodeError::Unsupported(
            "inherited tile boundaries outside the explicit frame layout limits",
        ));
    }
    Ok(())
}

pub(super) fn check(frame: &Av2CodedFrame) -> Result<(), DecodeError> {
    let info = frame.info();
    if info.tile_reuse_from_end.is_some()
        && !super::quantization::local_tip(frame)
        && info
            .tile_info
            .as_ref()
            .is_some_and(|tiles| tiles.layout.is_none())
        && local_tiles(frame)?
    {
        frame_layout(frame, None)?;
    }
    if !frame.config().syntax().prefix.single_picture_header_flag && inherited_size(frame).is_some()
    {
        if info.mfh_size_bit.is_none() || info.order_hint_bit.is_none_or(|bit| bit == 0) {
            return Err(DecodeError::InconsistentPicture);
        }
        if info.reference_slots().is_none() {
            return Err(DecodeError::MissingReference);
        }
    }
    Ok(())
}

/// Compare the backend's resolved parameters, including the flags that
/// control how it consumes entropy-coded segment IDs. Equal dimensions
/// or successful tile decoding alone cannot establish equivalence.
#[cfg(feature = "decode")]
pub(super) fn verify(frame: &Av2CodedFrame, raw: &rav2d::Picture) -> Result<(), DecodeError> {
    use DecodeError::MultiFrameMismatch;
    let mfh = selected(frame);
    if mfh.is_none() && !rewrite_segments(frame) && !local_tiles(frame)? {
        return Ok(());
    }
    let info = frame.info();
    let seq = frame.config().syntax();
    let hdr = raw
        .frame_hdr
        .as_ref()
        .ok_or(DecodeError::InconsistentPicture)?;
    if Some(hdr.id) != info.prefix.cur_mfh_id {
        return Err(MultiFrameMismatch("multi-frame header ID"));
    }
    let dimensions = info
        .coded_size(seq, mfh)
        .ok_or(DecodeError::MissingReference)?;
    if Some(dimensions) != u32::try_from(raw.p.w).ok().zip(u32::try_from(raw.p.h).ok()) {
        return Err(MultiFrameMismatch("frame dimensions"));
    }
    if let Some(tiles) = &info.tile_info
        && !super::quantization::local_tip(frame)
    {
        let actual = &hdr.tiling.t;
        let grid = tiles.grid();
        if grid.columns() != u16::from(actual.cols) || grid.rows() != u16::from(actual.rows) {
            return Err(MultiFrameMismatch("tile grid"));
        }
        let intra = info.prediction.is_none();
        let sb = seq.frame_superblock_size(intra);
        let (cols, rows) = tiles.tile_starts(seq, dimensions, frame.header().obu_type, intra);
        let samples = |start: &u16| u32::from(*start) * sb;
        if 64u32.checked_shl(u32::from(hdr.sb128)) != Some(sb)
            || !cols.eq(actual.col_start_sb[1..usize::from(actual.cols)]
                .iter()
                .map(samples))
            || !rows.eq(actual.row_start_sb[1..usize::from(actual.rows)]
                .iter()
                .map(samples))
        {
            return Err(MultiFrameMismatch("tile boundaries"));
        }
    }
    let Some(tools) = &info.tools else {
        return Ok(());
    };
    if mfh.is_some_and(|h| h.mfh_apply_deblocking_filter.is_some())
        && let Some(expected) = &tools.deblocking
    {
        let d = &hdr.deblock;
        let [vertical, horizontal] = d.level_y;
        if (d.sub_pu != 0) != expected.allow_df_sub_pu
            || [vertical, horizontal, d.level_u, d.level_v]
                != expected.apply_deblocking_filter.map(u8::from)
        {
            return Err(MultiFrameMismatch("deblocking filter flags"));
        }
        // §5.18.5.2. A missing horizontal delta inherits the vertical
        // value only when the horizontal filter is enabled.
        let bias = 1i16 << (seq.sequence_filter_config.df_par_bits_minus_2 + 1);
        let mut delta = expected
            .df_delta_q
            .map(|v| v.map_or(0, |v| i16::from(v) - bias));
        if expected.apply_deblocking_filter[1] && expected.df_delta_q[1].is_none() {
            delta[1] = delta[0];
        }
        let [y0, y1] = d.delta_q_y;
        if delta != [y0, y1, d.delta_q_u, d.delta_q_v].map(i16::from) {
            return Err(MultiFrameMismatch("deblocking filter deltas"));
        }
    }
    if let Some(seg) = &tools.segments.segmentation
        && rewrite_segments(frame)
    {
        let actual = &hdr.segmentation;
        if actual.enabled == 0
            || (actual.update_map != 0) != seg.segmentation_update_map
            || (actual.temporal != 0) != seg.segmentation_temporal_update
        {
            return Err(MultiFrameMismatch("segment map controls"));
        }
        let rows = match &seg.source {
            Av2SegmentSource::Sequence => &seq.sequence_segment_config.segments,
            Av2SegmentSource::MultiFrame => &mfh.ok_or(DecodeError::InconsistentPicture)?.segments,
            Av2SegmentSource::Frame(rows) => rows,
        };
        let d = &actual.d;
        for (i, row) in rows.iter().enumerate() {
            let enabled =
                [d.delta_q_mask, d.skip_mask, d.globalmv_mask].map(|mask| mask & (1 << i) != 0);
            if enabled != row.feature_enabled || d.delta_q[i] != row.delta_q() {
                return Err(MultiFrameMismatch("segment feature table"));
            }
        }
    }
    Ok(())
}

/// Keep the selected identifiers but remove defaults now signalled in
/// the projected sequence or frame. No second copy of a table or mask
/// should be interpreted by a decoder reading this private bitstream.
#[cfg(feature = "decode")]
pub(super) fn binding(frame: &Av2CodedFrame) -> Result<Option<Av2Obu>, DecodeError> {
    let Some(source) = frame.config().multi_frame() else {
        return Ok(None);
    };
    let h = source
        .multi_frame_header()
        .ok_or(DecodeError::InconsistentPicture)?;
    if h.frame_size.is_none() && h.mfh_apply_deblocking_filter.is_none() && h.segments.is_empty() {
        return Ok(Some(source.clone()));
    }
    let mut output = MsbBitWriter::new();
    for id in [h.mfh_seq_header_id, h.mfh_id_minus_1] {
        output
            .write_uvlc(u32::from(id))
            .map_err(Av2CodecError::from)?;
    }
    output.write_bit(false); // mfh_frame_size_present_flag
    output.write_bit(false); // mfh_deblocking_filter_update
    output.write_bit(false); // mfh_seg_info_present_flag
    output.write_bit(false); // obu_extension_flag
    output.write_bit(true); // trailing_one_bit
    Ok(Some(Av2Obu::try_new(source.header(), output.into_bytes())?))
}

/// §5.18.7.1 lets an MFH supersede even a fixed sequence table. Allow
/// changes in the backend sequence from the outset, since re-sending a
/// new sequence when the first such frame arrives would flush references.
#[cfg(feature = "decode")]
pub(super) fn fixed_table(seq: &Av2SequenceHeader) -> bool {
    let cfg = &seq.sequence_segment_config;
    !cfg.segments.is_empty() && !cfg.seq_allow_seg_info_change
}

#[cfg(feature = "decode")]
fn rewrite_segments(frame: &Av2CodedFrame) -> bool {
    frame.info().segmentation_from_end.is_some()
        && (fixed_table(frame.config().syntax())
            || selected(frame).is_some_and(|h| !h.segments.is_empty()))
}

#[cfg(feature = "decode")]
pub(super) fn needs_reframe(frame: &Av2CodedFrame) -> Result<bool, DecodeError> {
    Ok(
        (frame.info().mfh_size_bit.is_some() && inherited_size(frame).is_some())
            || frame.info().deblocking_from_end.is_some()
            || rewrite_segments(frame)
            || (frame.info().tile_reuse_from_end.is_some() && local_tiles(frame)?),
    )
}

#[cfg(feature = "decode")]
pub(super) fn write_tiles(
    frame: &Av2CodedFrame,
    end: usize,
    input: &mut MsbBitReader<'_>,
    output: &mut MsbBitWriter,
) -> Result<(), DecodeError> {
    let info = frame.info();
    let Some(distance) = info.tile_reuse_from_end else {
        return Ok(());
    };
    if !local_tiles(frame)? {
        return Ok(());
    }
    let position = end
        .checked_sub(usize::from(distance))
        .ok_or(DecodeError::InconsistentPicture)?;
    copy_to(input, output, position)?;
    let cfg = frame
        .config()
        .syntax()
        .sequence_tile_config
        .as_ref()
        .ok_or(DecodeError::InconsistentPicture)?;
    if cfg.allow_tile_info_change {
        input.skip_bits(1).map_err(Av2CodecError::from)?;
    }
    if info
        .tile_info
        .as_ref()
        .is_some_and(|tiles| tiles.layout.is_none())
    {
        frame_layout(frame, Some(output))?;
    }
    Ok(())
}

#[cfg(feature = "decode")]
pub(super) fn write_size_flag(
    frame: &Av2CodedFrame,
    input: &mut MsbBitReader<'_>,
    output: &mut MsbBitWriter,
) -> Result<(), DecodeError> {
    // The override bit immediately precedes order_hint (§5.18.2).
    let flag = frame
        .info()
        .order_hint_bit
        .and_then(|start| start.checked_sub(1))
        .ok_or(DecodeError::InconsistentPicture)?;
    copy_to(input, output, usize::from(flag))?;
    input.skip_bits(1).map_err(Av2CodecError::from)?;
    output.write_bit(true);
    Ok(())
}

#[cfg(feature = "decode")]
pub(super) fn write_size(
    frame: &Av2CodedFrame,
    position: u16,
    size: (u32, u32),
    input: &mut MsbBitReader<'_>,
    output: &mut MsbBitWriter,
) -> Result<(), DecodeError> {
    copy_to(input, output, usize::from(position))?;
    // Every inter list is explicit in the backend, including lists
    // ranked after resolving the inherited dimensions. No slot supplies
    // the size. Intra frames have an empty list and no found_ref bits.
    let slots = frame
        .info()
        .reference_slots()
        .ok_or(DecodeError::MissingReference)?;
    for _ in slots {
        output.write_bit(false);
    }
    write_dimensions(frame.config().syntax(), size, output)
}

#[cfg(feature = "decode")]
pub(super) fn write_tools(
    frame: &Av2CodedFrame,
    end: usize,
    input: &mut MsbBitReader<'_>,
    output: &mut MsbBitWriter,
) -> Result<(), DecodeError> {
    let seq = frame.config().syntax();
    let info = frame.info();
    let position = |distance: u16| {
        end.checked_sub(usize::from(distance))
            .ok_or(DecodeError::InconsistentPicture)
    };
    if let Some(distance) = info.segmentation_from_end
        && rewrite_segments(frame)
    {
        let cfg = &seq.sequence_segment_config;
        let seg = info
            .tools
            .as_ref()
            .and_then(|t| t.segments.segmentation.as_ref())
            .ok_or(DecodeError::InconsistentPicture)?;
        // Keep segmentation_enabled and the map/temporal update bits. An
        // 8/16-row mismatch suppresses both the MFH and sequence tables,
        // so the original frame has local rows without a reuse bit.
        copy_to(input, output, position(distance)? + 1)?;
        if selected(frame)
            .is_some_and(|h| h.segments.len() == cfg.max_segments() && h.mfh_allow_seg_info_change)
        {
            input.skip_bits(1).map_err(Av2CodecError::from)?;
        }
        if !cfg.segments.is_empty() {
            output.write_bit(matches!(seg.source, Av2SegmentSource::Sequence));
        }
        if matches!(seg.source, Av2SegmentSource::MultiFrame) {
            let mfh = selected(frame).ok_or(DecodeError::InconsistentPicture)?;
            for row in &mfh.segments {
                let [alt_q, skip, global] = row.feature_enabled;
                output.write_bit(alt_q);
                if alt_q {
                    output
                        .write_su(Av2Segment::ALT_Q_SIGNED_BITS, i32::from(row.feature_value))
                        .map_err(Av2CodecError::from)?;
                }
                output.write_bit(skip);
                output.write_bit(global);
            }
        }
    }
    if let Some(distance) = info.deblocking_from_end {
        copy_to(input, output, position(distance)?)?;
        // An ordinary inter frame already supplied allow_df_sub_pu.
        // Switch/RAS are projected as inter, with the flag inferred off.
        if info.switch_header.is_some() && seq.sequence_inter_config.enable_df_sub_pu {
            output.write_bit(false);
        }
        if selected(frame).is_some_and(|h| h.mfh_apply_deblocking_filter.is_some()) {
            let filter = info
                .tools
                .as_ref()
                .and_then(|t| t.deblocking.as_ref())
                .ok_or(DecodeError::InconsistentPicture)?;
            let [vertical, horizontal, u, v] = filter.apply_deblocking_filter;
            output.write_bit(vertical);
            output.write_bit(horizontal);
            if (vertical || horizontal)
                && seq.prefix.chroma_format_idc != Av2ChromaFormat::Monochrome
            {
                output.write_bit(u);
                output.write_bit(v);
            }
        }
    }
    Ok(())
}
