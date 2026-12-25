//! Ancillary data and fill extensions carried between channel elements.

use wire_codec::{BitCursor, FieldSpec, WireSchema};

use super::{DecodeError, Input, RawDataBlock};
use crate::decode::sbr;

#[derive(WireSchema)]
#[wire_transient(data_byte_align_flag)]
#[wire_transient(count)]
#[wire_transient(esc_count)]
#[wire_scope(data)]
#[wire_transient(data_stream_byte, hex)]
#[wire_scope(extension_payload)]
#[wire_scope(sbr_extension_data)]
#[wire_transient(extension_type)]
#[wire_transient(fill_nibble, hex)]
#[wire_transient(fill_byte, hex)]
#[wire_transient(other_bits, binary)]
#[wire_scope(dynamic_range_info)]
#[wire_transient(pce_tag_present)]
#[wire_transient(pce_instance_tag)]
#[wire_transient(drc_tag_reserved_bits)]
#[wire_transient(excluded_chns_present)]
#[wire_scope(excluded_channels)]
#[wire_transient(exclude_mask, binary)]
#[wire_transient(additional_excluded_chns)]
#[wire_transient(drc_bands_present)]
#[wire_transient(drc_band_incr)]
#[wire_transient(drc_bands_reserved_bits)]
#[wire_scope(band)]
#[wire_transient(drc_band_top)]
#[wire_transient(prog_ref_level_present)]
#[wire_transient(prog_ref_level)]
#[wire_transient(prog_ref_level_reserved_bits)]
#[wire_scope(control)]
#[wire_transient(dyn_rng_sgn)]
#[wire_transient(dyn_rng_ctl)]
struct Fields;

pub(super) fn data(b: &mut impl BitCursor, input: &mut Input<'_>) -> Result<(), DecodeError> {
    let f = &Fields::F;
    input.read(b, RawDataBlock::F.element_instance_tag, 4)?;
    let align = input.flag(b, f.data_byte_align_flag)?;
    let mut count = u32::from(input.read(b, f.count, 8)?);
    if count == 255 {
        count += u32::from(input.read(b, f.esc_count, 8)?);
    }
    if align {
        input.align(b)?;
    }
    for i in 0..count {
        b.scope_indexed(f.data, i, |b| input.read(b, f.data_stream_byte, 8))?;
    }
    Ok(())
}

pub(super) fn fill(
    b: &mut impl BitCursor,
    input: &mut Input<'_>,
    preceding: Option<(u8, bool)>,
    block: &mut RawDataBlock,
) -> Result<(), DecodeError> {
    let f = &Fields::F;
    let mut count = usize::from(input.read(b, f.count, 4)?);
    if count == 15 {
        count = 14 + usize::from(input.read(b, f.esc_count, 8)?);
    }
    let end = input.pos + count * 8;
    input.limit = end;
    let mut index = 0;
    while input.pos < end {
        b.scope_indexed(f.extension_payload, index, |b| {
            let start = input.pos;
            let kind = input.read(b, f.extension_type, 4)?;
            match kind {
                1 => {
                    let nibble = input.read(b, f.fill_nibble, 4)?;
                    if nibble != 0 {
                        return Err(input.invalid(b, f.fill_nibble, start + 4, nibble));
                    }
                    for i in 0..(end - input.pos) / 8 {
                        b.scope_indexed(f.data, i as u32, |b| {
                            let offset = input.pos;
                            let byte = input.read(b, f.fill_byte, 8)?;
                            if byte != 0xa5 {
                                return Err(input.invalid(b, f.fill_byte, offset, byte));
                            }
                            Ok(())
                        })?;
                    }
                }
                11 => b.scope(f.dynamic_range_info, |b| dynamic_range(b, input, end))?,
                13 | 14 => {
                    let Some((channel, pair)) = preceding.filter(|_| index == 0) else {
                        return Err(input.invalid(b, f.extension_type, start, kind));
                    };
                    match b.scope(f.sbr_extension_data, |b| {
                        sbr::read(b, input, channel, pair, kind == 14)
                    })? {
                        sbr::Payload::Decoded(packets) => block.sbr.extend(packets),
                        sbr::Payload::Pending(element) => block.pending_sbr.push(element),
                    }
                    // §4.5.2.1.5.2 forbids mixing any other extension with
                    // this SBR payload. Only its own alignment may follow.
                    if input.pos != end {
                        return Err(input.invalid(b, f.extension_type, start, kind));
                    }
                }
                _ => {
                    // Unspecified fill data and unrecognized extensions belong
                    // to this FIL only, even if the next ID starts mid-byte.
                    let mut part = 0;
                    while input.pos < end {
                        let width = (end - input.pos).min(64);
                        b.scope_indexed(f.data, part, |b| {
                            input.bits(b, f.other_bits, width as u32)
                        })?;
                        part += 1;
                    }
                }
            }
            Ok(())
        })?;
        index += 1;
    }
    input.limit = usize::MAX;
    Ok(())
}

/// The four presence flags occupy the remaining half of the first byte.
/// All optional groups are whole bytes. Check the declared FIL budget
/// before entering each one, independently of the outer packet size.
fn dynamic_range(
    b: &mut impl BitCursor,
    input: &mut Input<'_>,
    end: usize,
) -> Result<(), DecodeError> {
    let f = &Fields::F;
    let reserve = |pos: usize, field: FieldSpec| {
        if pos + 8 > end {
            Err(DecodeError::Invalid {
                field: field.descriptor().name,
                bit: pos,
                value: (end - pos) as i64,
            })
        } else {
            Ok(())
        }
    };
    if input.flag(b, f.pce_tag_present)? {
        reserve(input.pos + 3, f.pce_instance_tag)?;
        input.read(b, f.pce_instance_tag, 4)?;
        input.read(b, f.drc_tag_reserved_bits, 4)?;
    }
    if input.flag(b, f.excluded_chns_present)? {
        let mut i = 0;
        loop {
            reserve(input.pos + 2, f.exclude_mask)?;
            let more = b.scope_indexed(f.excluded_channels, i, |b| {
                input.read(b, f.exclude_mask, 7)?;
                input.flag(b, f.additional_excluded_chns)
            })?;
            if !more {
                break;
            }
            i += 1;
        }
    }
    let mut bands = 1;
    if input.flag(b, f.drc_bands_present)? {
        reserve(input.pos + 1, f.drc_band_incr)?;
        bands += u32::from(input.read(b, f.drc_band_incr, 4)?);
        input.read(b, f.drc_bands_reserved_bits, 4)?;
        for i in 0..bands {
            reserve(input.pos + 1, f.drc_band_top)?;
            b.scope_indexed(f.band, i, |b| input.read(b, f.drc_band_top, 8))?;
        }
    }
    if input.flag(b, f.prog_ref_level_present)? {
        reserve(input.pos, f.prog_ref_level)?;
        input.read(b, f.prog_ref_level, 7)?;
        input.flag(b, f.prog_ref_level_reserved_bits)?;
    }
    for i in 0..bands {
        reserve(input.pos, f.dyn_rng_ctl)?;
        b.scope_indexed(f.control, i, |b| {
            input.flag(b, f.dyn_rng_sgn)?;
            input.read(b, f.dyn_rng_ctl, 7)
        })?;
    }
    Ok(())
}
