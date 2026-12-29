//! Ancillary data and fill extensions carried between channel elements.

use wire_codec::{BitCursor, InspectLabel, WireSchema};

pub mod spatial;

use super::{DecodeError, Input, RawDataBlock};
use crate::decode::sbr;

/// Four-bit MPEG-4 Audio extension_type. Keep unassigned values distinct
/// when their enclosing FIL element provides an independent length.
#[derive(Clone, Copy, Debug, Eq, PartialEq, wire_codec::InspectLabel)]
#[inspect(table = "aac.extension_type", spec = media_standards::ISO_14496_3_2019, clause = "4.4.2.7")]
#[repr(u8)]
pub enum ExtensionType {
    #[inspect(value = 0, label = "EXT_FILL")]
    Fill = 0,
    #[inspect(value = 1, label = "EXT_FILL_DATA")]
    FillData = 1,
    #[inspect(value = 2, label = "EXT_DATA_ELEMENT")]
    DataElement = 2,
    #[inspect(value = 3, label = "EXT_DATA_LENGTH")]
    DataLength = 3,
    #[inspect(value = 4, label = "EXT_UNI_DRC")]
    UniDrc = 4,
    #[inspect(value = 5, label = "Reserved (5)", status = reserved)]
    Reserved5 = 5,
    #[inspect(value = 6, label = "Reserved (6)", status = reserved)]
    Reserved6 = 6,
    #[inspect(value = 7, label = "Reserved (7)", status = reserved)]
    Reserved7 = 7,
    #[inspect(value = 8, label = "Reserved (8)", status = reserved)]
    Reserved8 = 8,
    #[inspect(value = 9, label = "EXT_LDSAC_DATA")]
    LowDelaySac = 9,
    #[inspect(value = 10, label = "EXT_SAOC_DATA")]
    Saoc = 10,
    #[inspect(value = 11, label = "EXT_DYNAMIC_RANGE")]
    DynamicRange = 11,
    #[inspect(value = 12, label = "EXT_SAC_DATA")]
    Sac = 12,
    #[inspect(value = 13, label = "EXT_SBR_DATA")]
    Sbr = 13,
    #[inspect(value = 14, label = "EXT_SBR_DATA_CRC")]
    SbrCrc = 14,
    #[inspect(value = 15, label = "Reserved (15)", status = reserved)]
    Reserved15 = 15,
}

impl ExtensionType {
    const ALL: [Self; 16] = [
        Self::Fill,
        Self::FillData,
        Self::DataElement,
        Self::DataLength,
        Self::UniDrc,
        Self::Reserved5,
        Self::Reserved6,
        Self::Reserved7,
        Self::Reserved8,
        Self::LowDelaySac,
        Self::Saoc,
        Self::DynamicRange,
        Self::Sac,
        Self::Sbr,
        Self::SbrCrc,
        Self::Reserved15,
    ];
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_14496_3_2019, syntax = "4.4.2.7", semantics = "4.5.2")]
pub struct ExtensionPayload {
    /// Type of the extension at the start of this bit range.
    #[wire(values = ExtensionType)]
    pub extension_type: ExtensionType,
    /// Includes the four type bits and excludes final byte alignment.
    #[wire(skip)]
    pub bits: std::ops::Range<usize>,
    /// MPEG Surround data carried by this particular ER extension.
    pub ld_spatial: Option<Box<spatial::SpatialData>>,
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
    doc = "1-bit DSE flag aligning the bitstream to a byte boundary before data_stream_byte."
)]
#[wire_transient(
    count,
    unit = "bytes",
    doc = "Byte count of a DSE (8 bits, 255 escapes to +esc_count) or FIL element (4 bits, 15 escapes to 14 + esc_count)."
)]
#[wire_transient(
    esc_count,
    unit = "bytes",
    doc = "8-bit escape count added to count when the base count reaches its escape value (255 for DSE, 15 for FIL)."
)]
#[wire_scope(
    data,
    doc = "One byte or chunk inside DSE, FIL fill bytes, or unrecognized extension payloads."
)]
#[wire_transient(
    data_stream_byte,
    hex,
    doc = "One 8-bit ancillary user data byte inside data_stream_element()."
)]
#[wire_scope(
    extension_payload,
    syntax = "4.4.2.7",
    doc = "Typed extension payload inside fill_element() or at the end of an ER block."
)]
#[wire_scope(
    sbr_extension_data,
    syntax = "4.4.2.8",
    semantics = "4.5.2.8",
    doc = "SBR extension payload (EXT_SBR_DATA or EXT_SBR_DATA_CRC) associated with the immediately preceding SCE or CPE."
)]
#[wire_transient(
    fill_nibble,
    hex,
    syntax = "4.4.2.7",
    constraint = "4.4.2.7",
    note = "Must be 0x0.",
    doc = "4-bit alignment nibble at the start of EXT_FILL_DATA."
)]
#[wire_transient(
    fill_byte,
    hex,
    syntax = "4.4.2.7",
    constraint = "4.4.2.7",
    note = "Must be 0xA5 (10100101).",
    doc = "8-bit padding byte inside EXT_FILL_DATA."
)]
#[wire_transient(
    other_bits,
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
    semantics = "4.5.2.14",
    doc = "1-bit flag indicating pce_instance_tag follows to bind this DRC payload to a specific PCE."
)]
#[wire_transient(
    pce_instance_tag,
    semantics = "4.5.2.14",
    doc = "4-bit element_instance_tag of the PCE to which this dynamic_range_info() applies."
)]
#[wire_transient(
    drc_tag_reserved_bits,
    semantics = "4.5.2.14",
    doc = "4-bit reserved field following pce_instance_tag in dynamic_range_info()."
)]
#[wire_transient(
    excluded_chns_present,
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
    binary,
    semantics = "4.5.2.14",
    doc = "7-bit channel exclusion mask (bit set excludes the corresponding channel from DRC)."
)]
#[wire_transient(
    additional_excluded_chns,
    semantics = "4.5.2.14",
    doc = "1-bit continuation flag indicating another 8-bit excluded_channels() chunk follows."
)]
#[wire_transient(
    drc_bands_present,
    semantics = "4.5.2.14",
    doc = "1-bit flag indicating multi-band DRC band definitions follow."
)]
#[wire_transient(
    drc_band_incr,
    semantics = "4.5.2.14",
    note = "Total DRC bands is drc_band_incr + 1.",
    doc = "4-bit count of additional DRC frequency bands beyond the first."
)]
#[wire_transient(
    drc_bands_reserved_bits,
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
    semantics = "4.5.2.14",
    doc = "8-bit upper frequency boundary of a DRC band in units of 4 spectral lines (actual top line = 4 * drc_band_top + 3)."
)]
#[wire_transient(
    prog_ref_level_present,
    semantics = "4.5.2.14",
    doc = "1-bit flag indicating prog_ref_level follows."
)]
#[wire_transient(
    prog_ref_level,
    semantics = "4.5.2.14",
    doc = "7-bit program reference loudness level in steps of -0.25 dB relative to full scale."
)]
#[wire_transient(
    prog_ref_level_reserved_bits,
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
    semantics = "4.5.2.14",
    doc = "1-bit DRC gain sign: 0 for boost (gain >= 1), 1 for attenuation (gain <= 1)."
)]
#[wire_transient(
    dyn_rng_ctl,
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
    payloads(b, input, count, Location::Fill(preceding), block)
}

/// ISO/IEC 14496-3 §4.4.2.3. An ER block has no FIL header or ID_END.
/// Its extension budget is the number of whole octets left *before*
/// byte_alignment(), starting at the current (possibly unaligned) bit.
pub(super) fn ordered_tail(
    b: &mut impl BitCursor,
    input: &mut Input<'_>,
    bits: usize,
    spatial: Option<spatial::Context<'_>>,
    block: &mut RawDataBlock,
) -> Result<(), DecodeError> {
    let count = (bits - input.pos) / 8;
    payloads(b, input, count, Location::Ordered(spatial), block)
}

#[derive(Clone, Copy)]
enum Location<'a> {
    Fill(Option<(u8, bool)>),
    Ordered(Option<spatial::Context<'a>>),
}

fn payloads(
    b: &mut impl BitCursor,
    input: &mut Input<'_>,
    count: usize,
    location: Location<'_>,
    block: &mut RawDataBlock,
) -> Result<(), DecodeError> {
    let f = &Fields::F;
    let field = ExtensionPayload::F.extension_type;
    let end = input.pos + count * 8;
    input.limit = end;
    let mut index = 0;
    while input.pos < end {
        b.scope_indexed(f.extension_payload, index, |b| {
            let start = input.pos;
            let kind = input.labeled(b, field, 4, &ExtensionType::ALL)?;
            use ExtensionType::*;
            let mut ld_spatial = None;
            match (kind, location) {
                (LowDelaySac, Location::Ordered(Some(state))) => {
                    ld_spatial = Some(Box::new(b.scope(ExtensionPayload::F.ld_spatial, |b| {
                        state.read(b, input, &block.extensions)
                    })?));
                }
                (FillData, _) => {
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
                (DynamicRange, _) => b.scope(f.dynamic_range_info, |b| dynamic_range(b, input))?,
                (Sbr | SbrCrc, Location::Fill(preceding)) => {
                    use crate::mpeg4_configuration::program_config_element::ObjectType;
                    let unsupported = match input.config.program_type() {
                        Some(ObjectType::AACMain) => Some("SBR on AAC Main"),
                        Some(ObjectType::AACLTP) => Some("SBR on AAC LTP"),
                        Some(ObjectType::AACSSR) => Some("SBR on AAC SSR"),
                        Some(ObjectType::AACLC) | None => None,
                    };
                    if let Some(tool) = unsupported {
                        return Err(
                            b.field_error(field, DecodeError::Unsupported { tool, bit: start })
                        );
                    }
                    let Some((channel, pair)) = preceding.filter(|_| index == 0) else {
                        return Err(input.invalid(b, field, start, kind as u8));
                    };
                    match b.scope(f.sbr_extension_data, |b| {
                        sbr::read(b, input, channel, pair, kind == SbrCrc)
                    })? {
                        sbr::Payload::Decoded(packets) => block.sbr.extend(packets),
                        sbr::Payload::Pending(element) => block.pending_sbr.push(element),
                    }
                    // §4.5.2.1.5.2 forbids mixing any other extension with
                    // this SBR payload. Only its own alignment may follow.
                    if input.pos != end {
                        return Err(input.invalid(b, field, start, kind as u8));
                    }
                }
                (_, Location::Ordered(_)) if kind != Fill => {
                    return Err(b.field_error(
                        field,
                        DecodeError::Unsupported {
                            tool: kind.value_info().map_or("ER extension", |info| info.label),
                            bit: start,
                        },
                    ));
                }
                _ => {
                    // EXT_FILL consumes its remaining budget. An unknown
                    // extension inside a length-delimited FIL cannot consume
                    // any of the next element ID, even if not byte-aligned.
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
            block.extensions.push(ExtensionPayload {
                extension_type: kind,
                ld_spatial,
                bits: start..input.pos,
            });
            Ok(())
        })?;
        index += 1;
    }
    input.limit = usize::MAX;
    Ok(())
}

/// The four presence flags occupy the remaining half of the first byte.
/// All optional groups are whole bytes. Check the extension budget
/// before entering each one, independently of the outer packet size.
fn dynamic_range(b: &mut impl BitCursor, input: &mut Input<'_>) -> Result<(), DecodeError> {
    let f = &Fields::F;
    // Account for the presence flags still to come without shifting the
    // reported bit. Mark the field that announced the missing group.
    if input.flag(b, f.pce_tag_present)? {
        input
            .reserve(b, f.pce_instance_tag, 8 + 3)
            .map_err(|err| b.field_error(f.pce_tag_present, err))?;
        input.read(b, f.pce_instance_tag, 4)?;
        input.read(b, f.drc_tag_reserved_bits, 4)?;
    }
    if input.flag(b, f.excluded_chns_present)? {
        let mut i = 0;
        loop {
            input
                .reserve(b, f.exclude_mask, 8 + 2)
                .map_err(|err| b.field_error(f.excluded_chns_present, err))?;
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
        input
            .reserve(b, f.drc_band_incr, 8 + 1)
            .map_err(|err| b.field_error(f.drc_bands_present, err))?;
        bands += u32::from(input.read(b, f.drc_band_incr, 4)?);
        input.read(b, f.drc_bands_reserved_bits, 4)?;
        for i in 0..bands {
            input
                .reserve(b, f.drc_band_top, 8 + 1)
                .map_err(|err| b.field_error(f.drc_band_incr, err))?;
            b.scope_indexed(f.band, i, |b| input.read(b, f.drc_band_top, 8))?;
        }
    }
    if input.flag(b, f.prog_ref_level_present)? {
        input
            .reserve(b, f.prog_ref_level, 8)
            .map_err(|err| b.field_error(f.prog_ref_level_present, err))?;
        input.read(b, f.prog_ref_level, 7)?;
        input.flag(b, f.prog_ref_level_reserved_bits)?;
    }
    for i in 0..bands {
        b.scope_indexed(f.control, i, |b| {
            input.flag(b, f.dyn_rng_sgn)?;
            input.read(b, f.dyn_rng_ctl, 7)
        })?;
    }
    Ok(())
}
