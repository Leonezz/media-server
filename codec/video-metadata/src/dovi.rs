//! Dolby Vision RPU framing. The elementary stream carries the VDR
//! processing profile, which is distinct from the container's DV profile.
//! Mapping, display metadata and the integrity trailer remain one raw range.

use wire_codec::{
    BitCursor, DEFAULT_MAX_WIRE_FRAME_LEN, FieldSpec, InspectReport, WireCodecError,
    WireCodecResult, WireSchema,
    inspect::{OwnedRbspBitReader, TracedBitSource},
    inspect_rbsp,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(
    name = "dolby_vision_rpu",
    reference(spec = media_standards::DOVI_EMDF_3_5, role = informative),
    reference(spec = media_standards::DOVI_RPU_HEADER_3_5, role = informative),
    doc = "Dolby Vision reference processing unit carried in an HEVC NAL unit or an EMDF payload."
)]
#[wire_transient(
    rpu_nal_prefix,
    hex,
    spec = media_standards::DOVI_AV1_3_5,
    doc = "HEVC RPU prefix byte (0x19), omitted inside the AV1 EMDF payload."
)]
#[wire_transient(
    emdf_version,
    spec = media_standards::DOVI_EMDF_3_5,
    doc = "Version of the extensible metadata delivery format (EMDF) container."
)]
#[wire_transient(
    key_id,
    spec = media_standards::DOVI_EMDF_3_5,
    doc = "EMDF key identifier, 6 for the Dolby Vision envelope."
)]
#[wire_transient(
    emdf_payload_id,
    spec = media_standards::DOVI_EMDF_3_5,
    doc = "Five-bit payload identifier. The escape value 31 introduces an extension."
)]
#[wire_transient(
    emdf_payload_id_ext,
    spec = media_standards::DOVI_EMDF_3_5,
    doc = "Variable-length identifier extension, 225 for a Dolby Vision RPU."
)]
#[wire_transient(
    smploffste,
    spec = media_standards::DOVI_EMDF_3_5,
    doc = "Signals the presence of a sample offset."
)]
#[wire_transient(
    duratione,
    spec = media_standards::DOVI_EMDF_3_5,
    doc = "Signals the presence of a payload duration."
)]
#[wire_transient(
    groupide,
    spec = media_standards::DOVI_EMDF_3_5,
    doc = "Signals the presence of a group identifier."
)]
#[wire_transient(
    codecdatae,
    spec = media_standards::DOVI_EMDF_3_5,
    doc = "Signals the presence of codec-specific configuration data."
)]
#[wire_transient(
    discard_unknown_payload,
    spec = media_standards::DOVI_EMDF_3_5,
    doc = "Indicates whether an unknown payload may be discarded."
)]
#[wire_scope(
    group,
    spec = media_standards::DOVI_EMDF_3_5,
    doc = "One group of a variable-width EMDF integer, including its continuation bit."
)]
#[wire_transient(
    value,
    spec = media_standards::DOVI_EMDF_3_5,
    doc = "Data bits of this group, five for the identifier extension or eight for the payload size."
)]
#[wire_transient(
    read_more,
    spec = media_standards::DOVI_EMDF_3_5,
    doc = "One indicates another group in this integer."
)]
#[wire_transient(
    next_payload_id,
    spec = media_standards::DOVI_EMDF_3_5,
    doc = "Zero terminates the EMDF payload list."
)]
#[wire_transient(
    protection_length_primary,
    spec = media_standards::DOVI_EMDF_3_5,
    doc = "Length code for the primary EMDF protection field."
)]
#[wire_transient(
    protection_length_secondary,
    spec = media_standards::DOVI_EMDF_3_5,
    doc = "Length code for the secondary EMDF protection field."
)]
#[wire_transient(
    protection_bits_primary,
    spec = media_standards::DOVI_EMDF_3_5,
    doc = "Primary protection byte following the payload list."
)]
#[wire_transient(
    emdf_padding_one_bit,
    spec = media_standards::DOVI_AV1_3_5,
    doc = "One bit padding the EMDF envelope to the next byte boundary."
)]
#[wire_transient(
    rpu_type,
    spec = media_standards::DOVI_RPU_HEADER_3_5,
    doc = "Six-bit RPU type. Type 2 carries the VDR header."
)]
#[wire_opaque(
    rpu_payload_and_trailer,
    spec = media_standards::DOVI_RPU_HEADER_3_5,
    doc = "Remaining RPU bits after the type and any fixed fields, including the payload and trailer."
)]
pub struct Emdf {
    #[wire(unit = "bytes",
    spec = media_standards::DOVI_EMDF_3_5,
    doc = "Length of the RPU data excluding the EMDF trailer.")]
    pub emdf_payload_size: u16,
    #[wire(spec = media_standards::DOVI_RPU_HEADER_3_5,
    doc = "RPU carried without the transport prefix or EMDF framing.")]
    pub rpu: RpuHeader,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_RPU_HEADER_3_5)]
pub struct VdrHeader {
    #[wire(hex,
    spec = media_standards::DOVI_RPU_HEADER_3_5,
    doc = "Eleven-bit format code selecting the RPU syntax.")]
    pub rpu_format: u16,
    #[wire(spec = media_standards::DOVI_RPU_HEADER_3_5,
    doc = "VDR processing profile within the RPU, distinct from a container profile identifier.")]
    pub vdr_rpu_profile: u8,
    #[wire(spec = media_standards::DOVI_RPU_HEADER_3_5,
    doc = "VDR processing level within this RPU.")]
    pub vdr_rpu_level: u8,
    #[wire(spec = media_standards::DOVI_RPU_HEADER_3_5,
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
    let (header, used) = if kind == 2 {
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
