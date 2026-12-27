//! Dolby Vision RPU framing. The elementary stream carries the VDR
//! processing profile, which is distinct from the container's DV profile.
//! Both envelopes feed the same bounded logical data and integrity checks.
//! The fixed prefix and any outer framing bytes are not part of the CRC.

pub mod display;
pub mod mapping;
mod sequence;

pub use sequence::{
    Coefficients, EnhancementDepth, FixedPoint, MappingId, Processing, Sequence, VdrData, VdrHeader,
};

use wire_codec::{
    BitCursor, BitInspectWith, DEFAULT_MAX_WIRE_FRAME_LEN, FieldSpec, InspectReport, MsbBitReader,
    WireCodecError, WireCodecResult, WireSchema,
    crc::Crc32Msb,
    inspect::{OwnedRbspBitReader, RbspBitCursor},
    inspect_rbsp,
};

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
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
    other_rpu_data,
    spec = media_standards::DOVI_RPU_HEADER_3_5,
    doc = "Unrecognized RPU type. No VDR interpretation of the suffix is assumed."
)]
#[wire_transient(
    trailing_zero_bytes,
    spec = media_standards::DOVI_RPU_3_5,
    doc = "HEVC padding following the RPU terminator."
)]
pub struct Emdf {
    #[wire(unit = "bytes",
    spec = media_standards::DOVI_EMDF_3_5,
    doc = "Length of the RPU data excluding the EMDF trailer.")]
    pub emdf_payload_size: u16,
    #[wire(spec = media_standards::DOVI_RPU_HEADER_3_5,
    doc = "RPU carried without the transport prefix or EMDF framing.")]
    pub rpu: Rpu,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_RPU_3_5)]
#[wire_transient(rpu_terminator, hex, doc = "Fixed 0x80 byte terminating the RPU.")]
pub struct Vdr {
    #[wire(spec = media_standards::DOVI_RPU_HEADER_3_5, doc = "VDR processing parameters and their bounded payload.")]
    pub header: VdrHeader,
    #[wire(
        hex,
        doc = "CRC-32/MPEG-2 of the logical RPU, excluding the transport prefix, CRC and terminator."
    )]
    pub rpu_data_crc32: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Rpu {
    Vdr(Vdr),
    Other { rpu_type: u8, payload_bits: u32 },
}

const TYPE_BITS: u32 = 6;
const VDR_TYPE: u8 = 2;
const TERMINATOR: u8 = 0x80;
const TRAILER_BITS: u32 = u32::BITS + u8::BITS;

// Fixed-size indexed fields used by the mapping and display payloads.
fn indexed<T: Copy, const N: usize>(
    mut read: impl FnMut(u32) -> WireCodecResult<T>,
) -> WireCodecResult<[T; N]> {
    const {
        assert!(N > 0);
    }
    let mut values = [read(0)?; N];
    for (i, value) in values.iter_mut().enumerate().skip(1) {
        *value = read(i as u32)?;
    }
    Ok(values)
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

fn rpu_type(c: &mut impl BitCursor) -> WireCodecResult<u8> {
    c.u8_bits(Emdf::F.rpu_type, TYPE_BITS)
}

struct Payload;

impl BitInspectWith<Payload> for Rpu {
    type Error = WireCodecError;

    fn decode_traced_bits_with<C: BitCursor>(c: &mut C, _: Payload) -> WireCodecResult<Self> {
        let rpu_type = rpu_type(c)?;
        if rpu_type != VDR_TYPE {
            let payload_bits = sequence::remainder(c, Emdf::F.other_rpu_data)?;
            return Ok(Self::Other {
                rpu_type,
                payload_bits,
            });
        }
        // The VDR body cannot borrow even a single bit of the integrity
        // trailer. A short unit fails at the first unavailable field.
        let body_bits = sequence::remaining(c)?.saturating_sub(TRAILER_BITS);
        let header = c.scope(Vdr::F.header, |c| {
            c.msb_section::<VdrHeader, _>(body_bits, sequence::Body, |_| {})
        })?;
        let rpu_data_crc32 = c.u32_bits(Vdr::F.rpu_data_crc32, u32::BITS)?;
        fixed(c, Vdr::F.rpu_terminator, u8::BITS, TERMINATOR.into())?;
        Ok(Self::Vdr(Vdr {
            header,
            rpu_data_crc32,
        }))
    }
}

fn rpu(c: &mut impl BitCursor, bits: u32) -> WireCodecResult<Rpu> {
    let mut crc = Crc32Msb::mpeg2();
    let mut protected = bits.saturating_sub(TRAILER_BITS) / u8::BITS;
    let rpu = c.msb_section::<Rpu, _>(bits, Payload, |byte| {
        if protected != 0 {
            crc.update(&[byte]);
            protected -= 1;
        }
    })?;
    if let Rpu::Vdr(vdr) = &rpu
        && crc.finish() != vdr.rpu_data_crc32
    {
        return Err(c.field_error(
            Vdr::F.rpu_data_crc32,
            WireCodecError::InvalidData("Dolby Vision RPU CRC-32 mismatch"),
        ));
    }
    Ok(rpu)
}

pub const NAL_PREFIX: u8 = 0x19;

fn nalu(c: &mut impl RbspBitCursor, ebsp: &[u8]) -> WireCodecResult<Rpu> {
    if ebsp.len() > DEFAULT_MAX_WIRE_FRAME_LEN {
        return Err(WireCodecError::LengthOverflow {
            value: ebsp.len(),
            max: DEFAULT_MAX_WIRE_FRAME_LEN,
        });
    }
    fixed(c, Emdf::F.rpu_nal_prefix, 8, NAL_PREFIX.into())?;
    c.scope(Emdf::F.rpu, |c| {
        // Look ahead only to choose the framing. The prefix resets the
        // zero run, so the first logical octet is contiguous in the EBSP.
        // An unknown type has no VDR trailer or padding convention.
        let body = &ebsp[1..];
        if !body.is_empty() && rpu_type(&mut MsbBitReader::new(body))? != VDR_TYPE {
            return Ok(Rpu::Other {
                rpu_type: rpu_type(c)?,
                payload_bits: c.rbsp_remainder(Emdf::F.other_rpu_data)?,
            });
        }
        // A terminator resets the zero run. Trailing *logical* zeros
        // may include escapes, even a final 00 00 03 with no next octet.
        let content = body
            .iter()
            .rposition(|&byte| byte == TERMINATOR)
            .map(|i| i + 1)
            .filter(|&i| !OwnedRbspBitReader::new(&body[i..]).has_rbsp_stop_bit())
            .unwrap_or(body.len());
        let bits = OwnedRbspBitReader::new(&body[..content]).remaining_rbsp_bits()?;
        let parsed = rpu(c, bits)?;
        if content < body.len() {
            c.rbsp_remainder(Emdf::F.trailing_zero_bytes)?;
        }
        Ok(parsed)
    })
}

/// EBSP after the HEVC NAL unit header, including the RPU prefix.
pub fn decode_nalu(ebsp: &[u8]) -> WireCodecResult<Rpu> {
    nalu(&mut OwnedRbspBitReader::new(ebsp), ebsp)
}

pub fn inspect_nalu(ebsp: &[u8]) -> InspectReport<Rpu, WireCodecError> {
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
    let header = c.scope(f.rpu, |c| rpu(c, bytes * u8::BITS))?;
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
