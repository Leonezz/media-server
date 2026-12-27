//! Switch and random access switch pictures use inter prediction but
//! infer several controls that rav2d 0.4.4 reads unconditionally. Keep the
//! source reference map and output decisions in the assembler (§5.18.2).

use super::DecodeError;
use crate::{assembly::Av2CodedFrame, obu::Av2ObuType};

pub(super) fn check(frame: &Av2CodedFrame) -> Result<(), DecodeError> {
    let info = frame.info();
    let seq = frame.config().syntax();
    if info.restricted_references != 0 && info.restricted_prediction_switch != Some(true) {
        return Err(DecodeError::Unsupported(
            "inter prediction from restricted reference pictures",
        ));
    }
    if let Some(reference) = info.switch_reference {
        // The backend sees the projected source as an inter picture.
        // In §7.8 it may visit that picture's references recursively.
        // A final switch preceded only by intra pictures cannot reorder
        // the stack: every other vertex has already been visited. Its
        // own stored motion must also have unrestricted sources (§7.9).
        if !matches!(frame.header().obu_type, Av2ObuType::RegularTileGroup)
            || info
                .prediction
                .is_some_and(|p| p.use_ref_frame_mvs && !reference.motion_field_compatible)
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
    if info.restricted_prediction_switch.is_none() {
        return Ok(());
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
    // §6.17.2 permits only the samples of a restricted reference. With
    // one source there is no cross-reference MV projection (§7.12.2.16).
    // The switch already disables temporal MVs, TIP, skip mode and BAWP.
    // A single new origin can preserve the signed distance to one source.
    if info.restricted_prediction_switch == Some(true)
        && (info.restricted_references != 1
            || info.reference_slots().is_none_or(|slots| slots.len() != 1))
    {
        return Err(DecodeError::Unsupported(
            "switch prediction with multiple restricted reference candidates",
        ));
    }
    if let Some(restoration) = &tools.restoration {
        let header = info.switch_header.ok_or(DecodeError::InconsistentPicture)?;
        for (plane, source) in restoration.planes.iter().enumerate() {
            if !source.frame_filters_on {
                continue;
            }
            let bank = header.wiener[plane].ok_or(DecodeError::InconsistentPicture)?;
            needs_group_bit(frame, plane, source.classes.len(), bank.reference_classes)?;
        }
    }
    Ok(())
}

/// rav2d initially predicts group 1 when it contains at least three
/// reference filters, otherwise group 2. Choose group 0 by signalling
/// use_alt_group and, only when both other groups exist, group_bit.
fn needs_group_bit(
    frame: &Av2CodedFrame,
    plane: usize,
    classes: usize,
    references: u8,
) -> Result<bool, DecodeError> {
    const SMALL_BANK: usize = 16;
    let cfg = frame
        .config()
        .syntax()
        .sequence_filter_config
        .lr_tools_disable
        .ok_or(DecodeError::InconsistentPicture)?;
    if plane != 0 || cfg.luma_pc_wiener_disabled {
        // With PC disabled the backend still populates group 2 with
        // the empty space in its small bank. Never predict from an
        // empty group or rely on a wrapped group size.
        let occupied = classes + usize::from(references);
        if occupied == SMALL_BANK && references > 2 {
            return Ok(false);
        }
        if occupied >= SMALL_BANK {
            return Err(DecodeError::Unsupported(
                "switch Wiener predictor bank with an empty or overflowing backend group",
            ));
        }
    }
    Ok(references != 0)
}

#[cfg(feature = "decode")]
use {
    super::projection::{copy_to, write_explicit_slots},
    crate::{
        errors::Av2CodecError,
        frame::{Av2RestorationPlane, Av2WienerClass, REFS_PER_FRAME},
    },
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
    hint: u8,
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
        .write_bits(u8::BITS, u64::from(hint))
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

/// Inverse of the bounded subexponential decoding in §§5.18.9.3–6.
/// All here use a predictor in the lower half (zero tap or group midpoint).
#[cfg(feature = "decode")]
fn write_symbol(
    output: &mut MsbBitWriter,
    n: u32,
    k: u32,
    predictor: u32,
    value: u32,
) -> Result<(), DecodeError> {
    if value >= n || predictor > n / 2 {
        return Err(DecodeError::InconsistentPicture);
    }
    let mut symbol = if value > 2 * predictor {
        value
    } else if value >= predictor {
        2 * (value - predictor)
    } else {
        2 * (predictor - value) - 1
    };
    let mut remaining = n;
    let mut bucket = 0u32;
    loop {
        let width = k + bucket.saturating_sub(1);
        let step = 1 << width;
        if remaining <= 3 * step {
            output
                .write_ns(remaining, symbol)
                .map_err(Av2CodecError::from)?;
            break;
        }
        output.write_bit(symbol >= step);
        if symbol < step {
            output
                .write_bits(width, u64::from(symbol))
                .map_err(Av2CodecError::from)?;
            break;
        }
        symbol -= step;
        remaining -= step;
        bucket += 1;
    }
    Ok(())
}

/// The backend counts reference filters even though §5.20.10.6 excludes
/// them on switches. This can displace the selected PC entry entirely.
/// Select the local zero predictor for every class and code the resolved
/// taps explicitly. Subsequent frames see the same filter bank.
#[cfg(feature = "decode")]
fn write_filters(
    output: &mut MsbBitWriter,
    source: &Av2RestorationPlane,
    chroma: bool,
    group_bit: bool,
) -> Result<(), DecodeError> {
    let bank = source
        .switch_filters(chroma)
        .ok_or(DecodeError::InconsistentPicture)?;
    let count = source.classes.len();
    for i in 0..count {
        // Either group 1 or 2 is initially predicted. After the first
        // match group 0 always wins, and its range grows by one per class.
        output.write_bit(i == 0);
        if i == 0 && group_bit {
            output.write_bit(false);
        }
        let n = i as u32 + 1;
        write_symbol(output, n, 4, n / 2, 0)?;
    }
    output
        .write_bits(count as u32, 0)
        .map_err(Av2CodecError::from)?; // merged_param
    for class in &bank[..count] {
        // rav2d 0.4.4 reads all chroma taps, with no symmetry flag.
        let taps = if chroma {
            output.write_bits(2, 3).map_err(Av2CodecError::from)?;
            &class[..]
        } else {
            output.write_bits(3, 7).map_err(Av2CodecError::from)?;
            &class[..16]
        };
        for (j, &value) in taps.iter().enumerate() {
            let (k, min) = Av2WienerClass::tap_domain(chroma, j);
            let offset = u32::try_from(i32::from(value) - min)
                .map_err(|_| DecodeError::InconsistentPicture)?;
            write_symbol(output, 1 << k, k - 3, min.unsigned_abs(), offset)?;
        }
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
    for bank in header.wiener.into_iter().flatten() {
        copy_to(input, output, position(bank.temporal_from_end)?)?;
        output.write_bit(false); // temporal_pred_flag (§5.18.7.11)
    }
    for (plane, bank) in header.wiener.into_iter().enumerate() {
        let Some(bank) = bank else { continue };
        let source = info
            .tools
            .as_ref()
            .and_then(|t| t.restoration.as_ref())
            .and_then(|r| r.planes.get(plane))
            .ok_or(DecodeError::InconsistentPicture)?;
        copy_to(input, output, position(bank.start_from_end)?)?;
        let width = bank
            .start_from_end
            .checked_sub(bank.end_from_end)
            .ok_or(DecodeError::InconsistentPicture)?;
        input
            .skip_bits(u32::from(width))
            .map_err(Av2CodecError::from)?;
        let group_bit =
            needs_group_bit(frame, plane, source.classes.len(), bank.reference_classes)?;
        write_filters(output, source, plane != 0, group_bit)?;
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
