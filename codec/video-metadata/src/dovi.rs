//! Dolby Vision RPU framing. The elementary stream carries the VDR
//! processing profile, which is distinct from the container's DV profile.
//! Mapping, display metadata and the integrity trailer remain one raw range.

use wire_codec::{
    BitCursor, DEFAULT_MAX_WIRE_FRAME_LEN, FieldSpec, InspectReport, WireCodecError,
    WireCodecResult, WireSchema,
    inspect::{OwnedRbspBitReader, TracedBitSource},
    inspect_rbsp,
};

#[derive(WireSchema)]
#[wire(name = "dolby_vision_rpu")]
#[wire_transient(rpu_nal_prefix, hex)]
#[wire_transient(emdf_version)]
#[wire_transient(key_id)]
#[wire_transient(emdf_payload_id)]
#[wire_scope(emdf_payload_id_ext)]
#[wire_transient(smploffste)]
#[wire_transient(duratione)]
#[wire_transient(groupide)]
#[wire_transient(codecdatae)]
#[wire_transient(discard_unknown_payload)]
#[wire_scope(emdf_payload_size)]
#[wire_scope(group)]
#[wire_transient(value)]
#[wire_transient(read_more)]
#[wire_transient(next_payload_id)]
#[wire_transient(protection_length_primary)]
#[wire_transient(protection_length_secondary)]
#[wire_transient(protection_bits_primary)]
#[wire_transient(emdf_padding_one_bit)]
#[wire_scope(rpu)]
#[wire_transient(rpu_type)]
#[wire_transient(rpu_format, hex)]
#[wire_transient(vdr_rpu_profile)]
#[wire_transient(vdr_rpu_level)]
#[wire_transient(vdr_seq_info_present_flag)]
#[wire_opaque(rpu_payload_and_trailer)]
struct Dolby;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RpuHeader {
    Vdr {
        rpu_format: u16,
        vdr_rpu_profile: u8,
        vdr_rpu_level: u8,
        vdr_seq_info_present_flag: bool,
    },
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
    let f = Dolby::F;
    let kind = c.u8_bits(f.rpu_type, 6)?;
    let (header, used) = if kind == 2 {
        (
            RpuHeader::Vdr {
                rpu_format: c.u16_bits(f.rpu_format, 11)?,
                vdr_rpu_profile: c.u8_bits(f.vdr_rpu_profile, 4)?,
                vdr_rpu_level: c.u8_bits(f.vdr_rpu_level, 4)?,
                vdr_seq_info_present_flag: c.bit(f.vdr_seq_info_present_flag)?,
            },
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
    fixed(c, Dolby::F.rpu_nal_prefix, 8, NAL_PREFIX.into())?;
    // Count logical bits using the same streaming escape rules as the cursor.
    let (_, total) = OwnedRbspBitReader::new(ebsp).eof_pos(0);
    c.scope(Dolby::F.rpu, |c| rpu(c, total - 8))
}

/// EBSP after the HEVC NAL unit header, including the RPU prefix.
pub fn decode_nalu(ebsp: &[u8]) -> WireCodecResult<RpuHeader> {
    nalu(&mut OwnedRbspBitReader::new(ebsp), ebsp)
}

pub fn inspect_nalu(ebsp: &[u8]) -> InspectReport<RpuHeader, WireCodecError> {
    inspect_rbsp(Dolby::SCHEMA.root, ebsp, |c| nalu(c, ebsp))
}

// In the specified EMDF profile both variable fields fit in two groups.
// Reject a continuation at the second flag, before it could consume the RPU.
fn variable(c: &mut impl BitCursor, width: u32, min: u32, max: u32) -> WireCodecResult<u32> {
    let f = Dolby::F;
    let mut value = 0;
    for i in 0..2 {
        let more = c.scope_indexed(f.group, i, |c| -> WireCodecResult<bool> {
            value |= c.u32_bits(f.value, width)?;
            c.try_map_bit(f.read_more, |more| {
                if (more && i == 1) || (!more && !(min..=max).contains(&value)) {
                    return Err(WireCodecError::InvalidData(
                        "invalid Dolby Vision EMDF variable field",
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

pub(super) fn emdf(c: &mut impl BitCursor) -> WireCodecResult<RpuHeader> {
    let f = Dolby::F;
    fixed(c, f.emdf_version, 2, 0)?;
    fixed(c, f.key_id, 3, 6)?;
    fixed(c, f.emdf_payload_id, 5, 31)?;
    c.scope(f.emdf_payload_id_ext, |c| variable(c, 5, 225, 225))?;
    fixed(c, f.smploffste, 1, 0)?;
    fixed(c, f.duratione, 1, 0)?;
    fixed(c, f.groupide, 1, 0)?;
    fixed(c, f.codecdatae, 1, 0)?;
    fixed(c, f.discard_unknown_payload, 1, 1)?;
    let bytes = c.scope(f.emdf_payload_size, |c| variable(c, 8, 6, 512))?;
    let header = c.scope(f.rpu, |c| rpu(c, bytes * 8))?;
    fixed(c, f.next_payload_id, 5, 0)?;
    fixed(c, f.protection_length_primary, 2, 1)?;
    fixed(c, f.protection_length_secondary, 2, 0)?;
    fixed(c, f.protection_bits_primary, 8, 0)?;
    while !c.is_byte_aligned() {
        fixed(c, f.emdf_padding_one_bit, 1, 1)?;
    }
    Ok(header)
}
