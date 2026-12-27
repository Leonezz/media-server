//! Switch and random access switch pictures use inter prediction but
//! infer several controls that rav2d 0.4.4 reads unconditionally. Keep the
//! source reference map and output decisions in the assembler (§5.18.2).

use super::DecodeError;
use crate::{assembly::Av2CodedFrame, obu::Av2ObuType};

pub(super) fn check(frame: &Av2CodedFrame) -> Result<(), DecodeError> {
    let info = frame.info();
    let seq = frame.config().syntax();
    if let Some(reference) = info.switch_reference {
        // The backend sees the projected source as an inter picture.
        // In §7.8 it may visit that picture's references recursively.
        // A final switch preceded only by intra pictures cannot reorder
        // the stack: every other vertex has already been visited.
        if !matches!(frame.header().obu_type, Av2ObuType::RegularTileGroup)
            || info
                .prediction
                .is_some_and(|p| p.use_ref_frame_mvs && !reference.last_after_intra)
        {
            return Err(DecodeError::Unsupported(
                "motion-field ordering with a switch reference",
            ));
        }
        let entropy = &seq.sequence_transform_quant_entropy_config;
        if info.primary_reference().is_some()
            && entropy.enable_avg_cdf
            && !entropy.avg_cdf_type
            && info
                .parameters
                .as_ref()
                .and_then(|p| p.disable_cross_frame_cdf_init)
                != Some(true)
        {
            return Err(DecodeError::Unsupported(
                "secondary CDF selection with a switch reference",
            ));
        }
    }
    let Some(restricted) = info.restricted_prediction_switch else {
        return Ok(());
    };
    if restricted {
        return Err(DecodeError::Unsupported(
            "switch frames that restrict earlier reference pictures",
        ));
    }
    if info.reference_slots().is_none_or(<[u8]>::is_empty)
        || info.switch_header.is_none()
        || info.refresh_mask().is_none()
    {
        return Err(DecodeError::Unsupported(
            "switch frames without resolved reference slots",
        ));
    }
    let tools = info
        .tools
        .as_ref()
        .ok_or(DecodeError::InconsistentPicture)?;
    // These block-level decisions differ between SWITCH_FRAME and
    // INTER_FRAME (§§5.20.7, 5.20.10). Rewriting headers cannot fix them.
    if tools.reference_select {
        return Err(DecodeError::Unsupported("compound switch prediction"));
    }
    if let Some(restoration) = &tools.restoration {
        // §5.20.10.6 excludes every reference filter on SWITCH_FRAME.
        // rav2d still visits the referenced banks and unconditionally
        // constructs a third (PC Wiener) predictor group.
        if restoration
            .planes
            .iter()
            .skip(1)
            .any(|p| p.frame_filters_on)
        {
            return Err(DecodeError::Unsupported(
                "switch frame with chroma Wiener filter predictors",
            ));
        }
        if restoration.planes[0].frame_filters_on {
            let header = info.switch_header.ok_or(DecodeError::InconsistentPicture)?;
            if header.wiener_luma_from_end.is_none() {
                return Err(DecodeError::InconsistentPicture);
            }
            let luma = &restoration.planes[0];
            let uses_pc = luma
                .matches
                .iter()
                .any(|m| usize::from(m.match_index) >= luma.classes.len());
            if (header.wiener_match_from_end.is_some() && uses_pc)
                || seq
                    .sequence_filter_config
                    .lr_tools_disable
                    .is_none_or(|cfg| cfg.luma_pc_wiener_disabled)
            {
                return Err(DecodeError::Unsupported(
                    "switch frame with a different luma Wiener predictor dictionary",
                ));
            }
        }
    }
    Ok(())
}

#[cfg(feature = "decode")]
use {
    super::projection::{copy_to, write_explicit_slots},
    crate::{errors::Av2CodecError, frame::REFS_PER_FRAME},
    wire_codec::{BitRead, BitWrite, MsbBitReader, MsbBitWriter},
};

/// With short refresh only the first updated slot needs to be installed.
/// §7.23 invalidates every other selected slot. Subsequent reference lists
/// come from the assembler, so stale backend aliases are never selected.
#[cfg(feature = "decode")]
pub(super) fn refresh_mask(frame: &Av2CodedFrame) -> Option<u16> {
    let mask = frame.info().refresh_mask()?;
    let inter = &frame.config().syntax().sequence_inter_config;
    Some(
        if frame.info().switch_header.is_some() && inter.enable_short_refresh_frame_flags {
            mask.isolate_lowest_one()
        } else {
            mask
        },
    )
}

/// Reproduce the inferred PRIMARY_REF_NONE of a switch, or preserve the
/// primary chosen without switch candidates in a subsequent frame.
#[cfg(feature = "decode")]
fn write_primary(frame: &Av2CodedFrame, output: &mut MsbBitWriter) -> Result<(), DecodeError> {
    let info = frame.info();
    let no_cross = info
        .parameters
        .as_ref()
        .and_then(|p| p.disable_cross_frame_cdf_init);
    output.write_bit(true);
    output.write_bit(no_cross.unwrap_or(false));
    output
        .write_bits(
            3,
            u64::from(info.primary_reference().unwrap_or(REFS_PER_FRAME)),
        )
        .map_err(Av2CodecError::from)?;
    Ok(())
}

#[cfg(feature = "decode")]
pub(super) fn needs_primary(frame: &Av2CodedFrame) -> bool {
    let info = frame.info();
    info.switch_reference.is_some()
        && info
            .parameters
            .as_ref()
            .is_some_and(|p| p.primary_ref_frame.is_none())
}

#[cfg(feature = "decode")]
pub(super) fn write_prefix(
    frame: &Av2CodedFrame,
    input: &mut MsbBitReader<'_>,
    output: &mut MsbBitWriter,
) -> Result<(), DecodeError> {
    let info = frame.info();
    let Some(header) = info.switch_header else {
        if let Some(reference) = info.switch_reference
            && needs_primary(frame)
        {
            copy_to(input, output, usize::from(reference.primary_bit))?;
            input.skip_bits(2).map_err(Av2CodecError::from)?;
            write_primary(frame, output)?;
        }
        return Ok(());
    };
    let seq = frame.config().syntax();
    let inter = &seq.sequence_inter_config;
    let invalid = || DecodeError::InconsistentPicture;
    let slots = info
        .reference_slots()
        .ok_or(DecodeError::MissingReference)?;
    let mask = refresh_mask(frame).ok_or(DecodeError::MissingReference)?;
    let hint = info.order_hint.ok_or_else(invalid)?;
    let mfh = info.prefix.cur_mfh_id.ok_or_else(invalid)?;
    let (width, height) = info.coded_size(seq, None).ok_or_else(invalid)?;
    input
        .skip_bits(u32::from(header.prediction_bit))
        .map_err(Av2CodecError::from)?;
    output.write_bit(true); // is_first_tile_group
    output
        .write_uvlc(u32::from(mfh))
        .map_err(Av2CodecError::from)?;
    if let Some(id) = info.prefix.seq_header_id_in_frame_header {
        output
            .write_uvlc(u32::from(id))
            .map_err(Av2CodecError::from)?;
    }
    output.write_bit(true); // frame_is_inter
    output.write_bit(info.immediate_output_frame);
    if !info.immediate_output_frame && !seq.prefix.monotonic_output_order_flag {
        output.write_bit(info.implicit_output_frame);
    }
    output.write_bit(true); // frame_size_override_flag
    output
        .write_bits(
            u32::from(inter.order_hint_bits_minus_1.ok_or_else(invalid)?) + 1,
            u64::from(hint),
        )
        .map_err(Av2CodecError::from)?;
    write_primary(frame, output)?;
    if inter.enable_short_refresh_frame_flags {
        output.write_bit(mask != 0);
        if mask != 0 {
            let bits = u8::BITS - (seq.reference_slots() - 1).leading_zeros();
            output
                .write_bits(bits, u64::from(mask.trailing_zeros()))
                .map_err(Av2CodecError::from)?;
        }
    } else {
        output
            .write_bits(u32::from(seq.reference_slots()), u64::from(mask))
            .map_err(Av2CodecError::from)?;
    }
    write_explicit_slots(seq, slots, output)?;
    output
        .write_bits(slots.len() as u32, 0)
        .map_err(Av2CodecError::from)?; // found_ref
    for (minus_one, size) in [
        (seq.prefix.frame_width_bits_minus_1, width),
        (seq.prefix.frame_height_bits_minus_1, height),
    ] {
        output
            .write_bits(u32::from(minus_one) + 1, u64::from(size - 1))
            .map_err(Av2CodecError::from)?;
    }
    if inter.enable_ref_frame_mvs {
        output.write_bit(false);
    }
    Ok(())
}

#[cfg(feature = "decode")]
pub(super) fn write_tools(
    frame: &Av2CodedFrame,
    end: usize,
    input: &mut MsbBitReader<'_>,
    output: &mut MsbBitWriter,
) -> Result<(), DecodeError> {
    let info = frame.info();
    let Some(header) = info.switch_header else {
        return Ok(());
    };
    let inter = &frame.config().syntax().sequence_inter_config;
    let position = |distance| {
        end.checked_sub(usize::from(distance))
            .ok_or(DecodeError::InconsistentPicture)
    };
    if inter.enable_df_sub_pu && info.tools.as_ref().is_some_and(|t| t.deblocking.is_some()) {
        copy_to(input, output, position(header.deblocking_from_end)?)?;
        output.write_bit(false);
    }
    if let Some(distance) = header.wiener_luma_from_end {
        copy_to(input, output, position(distance)?)?;
        output.write_bit(false); // temporal_pred_flag (§5.18.7.11)
    }
    if let Some(distance) = header.wiener_match_from_end {
        // An added reference group makes the first use_alt_group
        // ambiguous. Group 0 has just one entry here (no position
        // bits). It then wins every prediction because check() requires
        // that all matches come from that same, unchanged local group.
        copy_to(input, output, position(distance)?)?;
        output.write_bit(false); // group_bit
    }
    // §5.18.7.12 only reads the reuse flags on INTER_FRAME. Preserve
    // the independent parameters of each enabled switch plane.
    for distance in header.ccso_from_end.into_iter().flatten() {
        copy_to(input, output, position(distance)?)?;
        output.write_bit(false); // reuse_ccso
        output.write_bit(false); // sb_reuse_ccso
    }
    copy_to(input, output, position(header.skip_from_end)?)?;
    output.write_bit(false); // skip_mode_present
    if inter.enable_bawp {
        // §5.20.7 excludes use_bawp on every switch block, including when
        // the original header enabled it.
        input.skip_bits(1).map_err(Av2CodecError::from)?;
        output.write_bit(false);
    }
    Ok(())
}
