//! Ancillary data and fill extensions carried between channel elements.

use wire_codec::{BitCursor, FieldSpec, WireSchema};

use super::{DecodeError, Input, RawDataBlock};
use crate::decode::sbr;

wire_codec::value_table! {
    ExtensionType, "aac.extension_type", media_standards::ISO_14496_3_2019, "4.4.2.7",
    [
        (Exact(0), Assigned, "EXT_FILL", "Unspecified filler bits."),
        (Exact(1), Assigned, "EXT_FILL_DATA", "A zero nibble followed by a sequence of 0xA5 fill bytes."),
        (Exact(2), Assigned, "EXT_DATA_ELEMENT", "Versioned data element."),
        (Exact(3), Assigned, "EXT_DATA_LENGTH", "Container with an explicit extension payload length."),
        (Exact(4), Assigned, "EXT_UNI_DRC", "Unified dynamic range control."),
        (Range(5, 8), Reserved, "Reserved", "Reserved for compatible extensions."),
        (Exact(9), Assigned, "EXT_LDSAC_DATA", "Low-delay MPEG Surround data."),
        (Exact(10), Assigned, "EXT_SAOC_DATA", "Spatial audio object coding data."),
        (Exact(11), Assigned, "EXT_DYNAMIC_RANGE", "Dynamic range control parameters."),
        (Exact(12), Assigned, "EXT_SAC_DATA", "MPEG Surround data."),
        (Exact(13), Assigned, "EXT_SBR_DATA", "Spectral band replication without a CRC."),
        (Exact(14), Assigned, "EXT_SBR_DATA_CRC", "Spectral band replication with a CRC."),
        (Exact(15), Assigned, "EXT_SAOC_DE_DATA", "Spatial audio object coding data for dialogue enhancement."),
    ]
}

/// Syntax elements of data_stream_element(), fill_element(), extension_payload(), and dynamic_range_info().
#[derive(WireSchema)]
#[wire(
    id = "extensions",
    spec = media_standards::ISO_14496_3_2019,
    syntax = "4.4.2",
    semantics = "4.5.2"
)]
#[wire_transient(
    data_byte_align_flag,
    domain = Flag,
    doc = "1-bit DSE flag aligning the bitstream to a byte boundary before data_stream_byte."
)]
#[wire_transient(
    count,
    domain = Numeric,
    unit = "bytes",
    doc = "Byte count of a DSE (8 bits, 255 escapes to +esc_count) or FIL element (4 bits, 15 escapes to 14 + esc_count)."
)]
#[wire_transient(
    esc_count,
    domain = Numeric,
    unit = "bytes",
    doc = "8-bit escape count added to 255 for DSE or to 14 for FIL after the corresponding escape code."
)]
#[wire_scope(
    data,
    doc = "One byte or chunk inside DSE, FIL fill bytes, or unrecognized extension payloads."
)]
#[wire_transient(
    data_stream_byte,
    domain = Opaque,
    hex,
    doc = "One 8-bit ancillary user data byte inside data_stream_element()."
)]
#[wire_scope(
    extension_payload,
    syntax = "4.4.2.7",
    doc = "Typed extension payload carried inside fill_element()."
)]
#[wire_scope(
    sbr_extension_data,
    syntax = "4.4.2.8",
    semantics = "4.5.2.8",
    doc = "SBR extension payload (EXT_SBR_DATA or EXT_SBR_DATA_CRC) associated with the immediately preceding SCE or CPE."
)]
#[wire_transient(
    extension_type,
    values = ExtensionType,
    syntax = "4.4.2.7",
    note = "EXT_SBR_DATA and EXT_SBR_DATA_CRC occupy the entire extension payload of a fill element.",
    doc = "4-bit extension_payload() type discriminator."
)]
#[wire_transient(
    fill_nibble,
    domain = Fixed,
    hex,
    syntax = "4.4.2.7",
    constraint = "4.4.2.7",
    note = "Must be 0x0.",
    doc = "4-bit alignment nibble at the start of EXT_FILL_DATA."
)]
#[wire_transient(
    fill_byte,
    domain = Fixed,
    hex,
    syntax = "4.4.2.7",
    constraint = "4.4.2.7",
    note = "Must be 0xA5 (10100101).",
    doc = "8-bit padding byte inside EXT_FILL_DATA."
)]
#[wire_transient(
    other_bits,
    domain = Opaque,
    binary,
    syntax = "4.4.2.7",
    doc = "Opaque bits of EXT_FILL or an unrecognized extension_payload() type skipped within the FIL budget."
)]
#[wire_scope(
    dynamic_range_info,
    syntax = "4.4.2.7",
    semantics = "4.5.2.14",
    doc = "Dynamic Range Control payload (EXT_DYNAMIC_RANGE) carrying band limits, reference level, and gain controls."
)]
#[wire_transient(
    pce_tag_present,
    domain = Flag,
    semantics = "4.5.2.14",
    doc = "1-bit flag indicating pce_instance_tag follows to bind this DRC payload to a specific PCE."
)]
#[wire_transient(
    pce_instance_tag,
    domain = Identifier,
    semantics = "4.5.2.14",
    doc = "4-bit element_instance_tag of the PCE to which this dynamic_range_info() applies."
)]
#[wire_transient(
    drc_tag_reserved_bits,
    domain = Reserved,
    semantics = "4.5.2.14",
    doc = "4-bit reserved field following pce_instance_tag in dynamic_range_info()."
)]
#[wire_transient(
    excluded_chns_present,
    domain = Flag,
    semantics = "4.5.2.14",
    doc = "1-bit flag indicating excluded_channels() bitmasks follow."
)]
#[wire_scope(
    excluded_channels,
    semantics = "4.5.2.14",
    doc = "One 8-bit excluded_channels() chunk masking up to 7 audio channels from DRC scaling."
)]
#[wire_transient(
    exclude_mask,
    domain = Bitmask,
    binary,
    semantics = "4.5.2.14",
    doc = "7-bit channel exclusion mask (bit set excludes the corresponding channel from DRC)."
)]
#[wire_transient(
    additional_excluded_chns,
    domain = Flag,
    semantics = "4.5.2.14",
    doc = "1-bit continuation flag indicating another 8-bit excluded_channels() chunk follows."
)]
#[wire_transient(
    drc_bands_present,
    domain = Flag,
    semantics = "4.5.2.14",
    doc = "1-bit flag indicating multi-band DRC band definitions follow."
)]
#[wire_transient(
    drc_band_incr,
    domain = Numeric,
    semantics = "4.5.2.14",
    note = "Total DRC bands is drc_band_incr + 1.",
    doc = "4-bit count of additional DRC frequency bands beyond the first."
)]
#[wire_transient(
    drc_bands_reserved_bits,
    domain = Reserved,
    semantics = "4.5.2.14",
    doc = "4-bit reserved field following drc_band_incr."
)]
#[wire_scope(
    band,
    semantics = "4.5.2.14",
    doc = "One DRC band upper-boundary entry."
)]
#[wire_transient(
    drc_band_top,
    domain = Numeric,
    semantics = "4.5.2.14",
    doc = "8-bit upper frequency boundary of a DRC band in units of 4 spectral lines (actual top line = 4 * drc_band_top + 3)."
)]
#[wire_transient(
    prog_ref_level_present,
    domain = Flag,
    semantics = "4.5.2.14",
    doc = "1-bit flag indicating prog_ref_level follows."
)]
#[wire_transient(
    prog_ref_level,
    domain = Numeric,
    semantics = "4.5.2.14",
    doc = "7-bit program reference loudness level in steps of -0.25 dB relative to full scale."
)]
#[wire_transient(
    prog_ref_level_reserved_bits,
    domain = Reserved,
    semantics = "4.5.2.14",
    doc = "1-bit reserved field following prog_ref_level."
)]
#[wire_scope(
    control,
    semantics = "4.5.2.14",
    doc = "One DRC band's sign and gain control pair."
)]
#[wire_transient(
    dyn_rng_sgn,
    domain = Flag,
    semantics = "4.5.2.14",
    doc = "1-bit DRC gain sign: 0 for boost (gain >= 1), 1 for attenuation (gain <= 1)."
)]
#[wire_transient(
    dyn_rng_ctl,
    domain = Numeric,
    semantics = "4.5.2.14",
    doc = "7-bit DRC gain magnitude encoded in steps of 0.25 dB."
)]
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
