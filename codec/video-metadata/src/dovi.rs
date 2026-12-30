//! Dolby Vision RPU framing. The elementary stream carries the VDR
//! processing profile, which is distinct from the container's DV profile.
//! Mapping, display metadata and the integrity trailer remain one raw range.

use wire_codec::{
    BitCursor, DEFAULT_MAX_WIRE_FRAME_LEN, FieldSpec, InspectReport, WireCodecError,
    WireCodecResult, WireSchema,
    inspect::{OwnedRbspBitReader, TracedBitSource},
    inspect_rbsp,
};

const VDR_RPU_TYPE: u8 = 2;

// The cited reference implementation defines a subset of these code spaces.
// Preserve all other values as read without assigning them a status.
wire_codec::value_table! {
    RpuType, "dolby.rpu_type", media_standards::DOVI_RPU_HEADER_3_5, None,
    [
        (Exact(VDR_RPU_TYPE as u64), Assigned, "VDR", "A VDR processing header follows the type."),
    ]
}

wire_codec::value_table! {
    RpuFormat, "dolby.rpu_format", media_standards::DOVI_RPU_HEADER_3_5, None,
    [
        (Exact(18), Assigned, "VDR format 18", "Format used by the default profile 5 and 8 RPU headers, with explicit bit depths in sequence information."),
    ]
}

wire_codec::value_table! {
    VdrProfile, "dolby.vdr_rpu_profile", media_standards::DOVI_RPU_HEADER_3_5, None,
    [
        (Exact(0), Assigned, "VDR profile 0", "Used by Dolby Vision profile 5 with a full-range base layer."),
        (Exact(1), Assigned, "VDR profile 1", "Shared by Dolby Vision profiles 4, 7 and 8. Sequence information distinguishes them."),
    ]
}

wire_codec::value_table! {
    VdrLevel, "dolby.vdr_rpu_level", media_standards::DOVI_RPU_HEADER_3_5, None,
    [
        (Exact(0), Assigned, "VDR level 0", "Processing level required by the Dolby Vision RPU header constraints."),
    ]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(
    name = "dolby_vision_rpu",
    reference(spec = media_standards::DOVI_EMDF_3_5, role = informative),
    reference(spec = media_standards::DOVI_RPU_HEADER_3_5, role = informative),
    doc = "Dolby Vision reference processing unit carried in an HEVC NAL unit or an EMDF payload."
)]
#[wire_transient(
    rpu_nal_prefix,
    domain = Fixed,
    hex,
    spec = media_standards::DOVI_AV1_3_5,
    doc = "HEVC RPU prefix byte (0x19), omitted inside the AV1 EMDF payload."
)]
#[wire_transient(
    emdf_version,
    domain = Fixed,
    spec = media_standards::DOVI_EMDF_3_5,
    doc = "Dolby Vision uses version 0 of the extensible metadata delivery format (EMDF)."
)]
#[wire_transient(
    key_id,
    domain = Fixed,
    spec = media_standards::DOVI_EMDF_3_5,
    doc = "EMDF key identifier, 6 for the Dolby Vision envelope."
)]
#[wire_transient(
    emdf_payload_id,
    domain = Fixed,
    spec = media_standards::DOVI_EMDF_3_5,
    doc = "The Dolby Vision payload identifier starts with the five-bit escape value 31."
)]
#[wire_transient(
    emdf_payload_id_ext,
    domain = Fixed,
    spec = media_standards::DOVI_EMDF_3_5,
    doc = "Variable-length identifier extension, 225 for a Dolby Vision RPU."
)]
#[wire_transient(
    smploffste,
    domain = Fixed,
    spec = media_standards::DOVI_EMDF_3_5,
    doc = "Zero omits the sample offset from the Dolby Vision envelope."
)]
#[wire_transient(
    duratione,
    domain = Fixed,
    spec = media_standards::DOVI_EMDF_3_5,
    doc = "Zero omits the payload duration from the Dolby Vision envelope."
)]
#[wire_transient(
    groupide,
    domain = Fixed,
    spec = media_standards::DOVI_EMDF_3_5,
    doc = "Zero omits the group identifier from the Dolby Vision envelope."
)]
#[wire_transient(
    codecdatae,
    domain = Fixed,
    spec = media_standards::DOVI_EMDF_3_5,
    doc = "Zero omits codec-specific configuration data from the Dolby Vision envelope."
)]
#[wire_transient(
    discard_unknown_payload,
    domain = Fixed,
    spec = media_standards::DOVI_EMDF_3_5,
    doc = "One permits discarding an unrecognised payload in the Dolby Vision envelope."
)]
#[wire_scope(
    group,
    spec = media_standards::DOVI_EMDF_3_5,
    doc = "One group of a variable-width EMDF integer, including its continuation bit."
)]
#[wire_transient(
    value,
    domain = Numeric,
    spec = media_standards::DOVI_EMDF_3_5,
    doc = "Data bits of this group, five for the identifier extension or eight for the payload size."
)]
#[wire_transient(
    read_more,
    domain = Flag,
    spec = media_standards::DOVI_EMDF_3_5,
    doc = "One indicates another group in this integer."
)]
#[wire_transient(
    next_payload_id,
    domain = Fixed,
    spec = media_standards::DOVI_EMDF_3_5,
    doc = "Zero terminates the EMDF payload list."
)]
#[wire_transient(
    protection_length_primary,
    domain = Fixed,
    spec = media_standards::DOVI_EMDF_3_5,
    doc = "The Dolby Vision envelope uses code 1 for one primary protection byte."
)]
#[wire_transient(
    protection_length_secondary,
    domain = Fixed,
    spec = media_standards::DOVI_EMDF_3_5,
    doc = "The Dolby Vision envelope uses code 0 to omit secondary protection."
)]
#[wire_transient(
    protection_bits_primary,
    domain = Fixed,
    spec = media_standards::DOVI_EMDF_3_5,
    doc = "The primary protection byte is zero in the Dolby Vision envelope."
)]
#[wire_transient(
    emdf_padding_one_bit,
    domain = Reserved,
    spec = media_standards::DOVI_AV1_3_5,
    doc = "One-valued padding bits aligning the EMDF envelope to a byte boundary."
)]
#[wire_transient(
    rpu_type,
    values = RpuType,
    spec = media_standards::DOVI_RPU_HEADER_3_5,
    doc = "Six-bit RPU type. Type 2 carries the VDR header."
)]
#[wire_opaque(
    rpu_payload_and_trailer,
    spec = media_standards::DOVI_RPU_HEADER_3_5,
    doc = "Remaining RPU bits after the type and any fixed fields, including the payload and trailer."
)]
pub struct Emdf {
    #[wire(domain = Numeric, unit = "bytes",
    spec = media_standards::DOVI_EMDF_3_5,
    doc = "Length of the RPU data excluding the EMDF trailer.")]
    pub emdf_payload_size: u16,
    #[wire(domain = Structure, spec = media_standards::DOVI_RPU_HEADER_3_5,
    doc = "RPU carried without the transport prefix or EMDF framing.")]
    pub rpu: RpuHeader,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_RPU_HEADER_3_5)]
pub struct VdrHeader {
    #[wire(values = RpuFormat, hex,
    spec = media_standards::DOVI_RPU_HEADER_3_5,
    doc = "Eleven-bit RPU format code. Zero in its three high bits selects explicit bit-depth syntax when sequence information is present.")]
    pub rpu_format: u16,
    #[wire(values = VdrProfile, spec = media_standards::DOVI_RPU_HEADER_3_5,
    doc = "VDR processing profile within the RPU, distinct from a container profile identifier.")]
    pub vdr_rpu_profile: u8,
    #[wire(values = VdrLevel, spec = media_standards::DOVI_RPU_HEADER_3_5,
    doc = "VDR processing level within this RPU.")]
    pub vdr_rpu_level: u8,
    #[wire(domain = Flag, spec = media_standards::DOVI_RPU_HEADER_3_5,
    doc = "Indicates whether video sequence information follows the fixed header.")]
    pub vdr_seq_info_present_flag: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RpuHeader {
    Vdr(VdrHeader),
    Other(u8),
}

fn fixed(
    c: &mut impl BitCursor,
    field: FieldSpec,
    width: u32,
    expected: u64,
) -> WireCodecResult<()> {
    c.try_map_bits(field, width, |value| {
        (value == expected)
            .then_some(())
            .ok_or(WireCodecError::InvalidData(
                "invalid Dolby Vision framing field",
            ))
    })
}

/// Both transports carry the same 6-bit type and, for type 2, 20 more bits
/// of fixed header. EMDF lengths are checked before entering this scope.
fn rpu(c: &mut impl BitCursor, bits: u32) -> WireCodecResult<RpuHeader> {
    let f = Emdf::F;
    let kind = c.u8_bits(f.rpu_type, 6)?;
    let (header, used) = if kind == VDR_RPU_TYPE {
        (
            RpuHeader::Vdr(VdrHeader {
                rpu_format: c.u16_bits(VdrHeader::F.rpu_format, 11)?,
                vdr_rpu_profile: c.u8_bits(VdrHeader::F.vdr_rpu_profile, 4)?,
                vdr_rpu_level: c.u8_bits(VdrHeader::F.vdr_rpu_level, 4)?,
                vdr_seq_info_present_flag: c.bit(VdrHeader::F.vdr_seq_info_present_flag)?,
            }),
            26,
        )
    } else {
        (RpuHeader::Other(kind), 6)
    };
    c.bit_range(f.rpu_payload_and_trailer, bits - used)?;
    Ok(header)
}

pub const NAL_PREFIX: u8 = 0x19;

fn nalu(c: &mut impl BitCursor, ebsp: &[u8]) -> WireCodecResult<RpuHeader> {
    if ebsp.len() > DEFAULT_MAX_WIRE_FRAME_LEN {
        return Err(WireCodecError::LengthOverflow {
            value: ebsp.len(),
            max: DEFAULT_MAX_WIRE_FRAME_LEN,
        });
    }
    fixed(c, Emdf::F.rpu_nal_prefix, 8, NAL_PREFIX.into())?;
    // Count logical bits using the same streaming escape rules as the cursor.
    let (_, total) = OwnedRbspBitReader::new(ebsp).eof_pos(0);
    c.scope(Emdf::F.rpu, |c| rpu(c, total - 8))
}

/// EBSP after the HEVC NAL unit header, including the RPU prefix.
pub fn decode_nalu(ebsp: &[u8]) -> WireCodecResult<RpuHeader> {
    nalu(&mut OwnedRbspBitReader::new(ebsp), ebsp)
}

pub fn inspect_nalu(ebsp: &[u8]) -> InspectReport<RpuHeader, WireCodecError> {
    inspect_rbsp(Emdf::SCHEMA.root, ebsp, |c| nalu(c, ebsp))
}

// In the specified EMDF profile both variable fields fit in two groups.
// Reject a continuation at the second flag, before it could consume the RPU.
fn variable(
    c: &mut impl BitCursor,
    field: FieldSpec,
    width: u32,
    min: u32,
    max: u32,
) -> WireCodecResult<u32> {
    let value = c.scope(field, |c| groups(c, width))?;
    if !(min..=max).contains(&value) {
        return Err(c.field_error(
            field,
            WireCodecError::ValueOutOfRange {
                value: value.into(),
                min: min.into(),
                max: max.into(),
            },
        ));
    }
    Ok(value)
}

fn groups(c: &mut impl BitCursor, width: u32) -> WireCodecResult<u32> {
    let f = Emdf::F;
    let mut value = 0;
    for i in 0..2 {
        let more = c.scope_indexed(f.group, i, |c| -> WireCodecResult<bool> {
            value |= c.u32_bits(f.value, width)?;
            c.try_map_bit(f.read_more, |more| {
                if more && i == 1 {
                    return Err(WireCodecError::InvalidData(
                        "Dolby Vision EMDF integer exceeds two groups",
                    ));
                }
                Ok(more)
            })
        })?;
        if !more {
            break;
        }
        value = (value + 1) << width;
    }
    Ok(value)
}

pub(super) fn emdf(c: &mut impl BitCursor) -> WireCodecResult<Emdf> {
    let f = Emdf::F;
    fixed(c, f.emdf_version, 2, 0)?;
    fixed(c, f.key_id, 3, 6)?;
    fixed(c, f.emdf_payload_id, 5, 31)?;
    variable(c, f.emdf_payload_id_ext, 5, 225, 225)?;
    fixed(c, f.smploffste, 1, 0)?;
    fixed(c, f.duratione, 1, 0)?;
    fixed(c, f.groupide, 1, 0)?;
    fixed(c, f.codecdatae, 1, 0)?;
    fixed(c, f.discard_unknown_payload, 1, 1)?;
    let bytes = variable(c, f.emdf_payload_size, 8, 6, 512)?;
    let header = c.scope(f.rpu, |c| rpu(c, bytes * 8))?;
    fixed(c, f.next_payload_id, 5, 0)?;
    fixed(c, f.protection_length_primary, 2, 1)?;
    fixed(c, f.protection_length_secondary, 2, 0)?;
    fixed(c, f.protection_bits_primary, 8, 0)?;
    while !c.is_byte_aligned() {
        fixed(c, f.emdf_padding_one_bit, 1, 1)?;
    }
    Ok(Emdf {
        emdf_payload_size: bytes as u16,
        rpu: header,
    })
}
