//! User data fields common to AVC and HEVC. Dispatch only on registered
//! identifiers. Unrecognised bytes stay visible in the enclosing payload.

use wire_codec::{BitCursor, BitRead, SyntaxValue, WireCodecError, WireCodecResult, WireSchema};

use super::{SeiReader, byte_range, skip_bytes};

#[derive(WireSchema)]
#[wire(
    doc = "Registered ITU-T T.35, ATSC A/53 caption, and unregistered UUID SEI user-data fields.",
    spec = media_standards::ATSC_A53_4_2007,
    informative = "6.2.3",
    reference(spec = media_standards::ATSC_A72_1_2023, clause = "7.4.2", role = informative),
    reference(spec = media_standards::H264_V15, clause = "Annex D.1", role = informative),
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = informative)
)]
#[wire_transient(
    itu_t_t35_country_code,
    hex,
    doc = "Country or area responsible for allocating the terminal provider code.",
    note = "0xFF signals an extension octet. 0xB5 selects the United States.",
    reference(spec = media_standards::T35_2000, clause = "Annex A", role = value_table),
    spec = media_standards::H264_V15,
    syntax = "Annex D.1",
    semantics = "Annex D.2",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = semantics)
)]
#[wire_transient(
    itu_t_t35_country_code_extension_byte,
    hex,
    doc = "Extended country or area code following the 0xFF escape octet.",
    reference(spec = media_standards::T35_2000, clause = "3.1", role = semantics),
    reference(spec = media_standards::T35_2000, clause = "Annex B", role = value_table),
    spec = media_standards::H264_V15,
    syntax = "Annex D.1",
    semantics = "Annex D.2",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = semantics)
)]
#[wire_transient(
    itu_t_t35_provider_code,
    hex,
    spec = media_standards::T35_2000,
    semantics = "3.2",
    reference(spec = media_standards::SCTE_128_1_2013, clause = "8.1", role = syntax),
    doc = "Terminal provider code allocated nationally. The US caption envelope uses two bytes.",
    note = "This reader checks for 0x0031 before looking for the ATSC identifier."
)]
#[wire_transient(
    user_identifier,
    fourcc,
    syntax = "Table 6.6",
    semantics = "6.2.3",
    doc = "32-bit ATSC user-data identifier FourCC.",
    note = "GA94 (0x47413934) selects ATSC picture user data."
)]
#[wire_transient(
    user_data_type_code,
    hex,
    syntax = "Table 6.6",
    semantics = "6.2.3",
    doc = "Payload discriminator following the GA94 identifier.",
    note = "0x03 selects closed-caption data."
)]
#[wire_scope(
    cc_data,
    syntax = "Table 6.7",
    semantics = "6.2.3.1",
    doc = "ATSC A/53 Part 4 closed-captioning data structure carrying CEA-608/CTA-708 constructs."
)]
#[wire_transient(
    reserved,
    syntax = "Table 6.7",
    doc = "Reserved high bit in the caption data header.",
    note = "Set to one in the 2007 syntax."
)]
#[wire_transient(
    process_cc_data_flag,
    semantics = "6.2.3.1",
    doc = "Flag indicating whether the following cc_count closed-caption constructs shall be processed.",
    note = "One requires processing the caption data. Zero permits discarding it."
)]
#[wire_transient(
    additional_data_flag,
    semantics = "6.2.3.1",
    doc = "Indicates additional user data after the terminating marker."
)]
#[wire_transient(
    cc_count,
    semantics = "6.2.3.1",
    unit = "constructs",
    doc = "5-bit count (0..=31) of 3-byte closed-caption constructs in this cc_data() structure."
)]
#[wire_transient(
    reserved_byte,
    hex,
    syntax = "Table 6.7",
    doc = "Reserved byte between the construct count and the caption list.",
    note = "Set to 0xFF in the 2007 syntax."
)]
#[wire_scope(
    cc_construct,
    syntax = "Table 6.7",
    doc = "Single 3-byte closed-caption data construct carrying one caption byte pair."
)]
#[wire_transient(
    marker_bits,
    binary,
    syntax = "Table 6.7",
    doc = "Fixed all-ones marker bits framing ATSC cc_construct entries and terminating cc_data().",
    note = "Five ones start each construct. Eight ones terminate the list."
)]
#[wire_transient(
    cc_valid,
    semantics = "6.2.3.1",
    doc = "One marks the following two caption bytes as valid."
)]
#[wire_transient(
    cc_type,
    semantics = "6.2.3.1",
    doc = "Two-bit selector for the caption field or digital packet role of the following byte pair."
)]
#[wire_transient(
    cc_data_1,
    semantics = "6.2.3.1",
    hex,
    doc = "First closed-caption data byte of the construct."
)]
#[wire_transient(
    cc_data_2,
    semantics = "6.2.3.1",
    hex,
    doc = "Second closed-caption data byte of the construct."
)]
#[wire_transient(
    uuid_iso_iec_11578,
    doc = "128-bit UUID identifying the syntax and owner of an unregistered SEI user-data payload.",
    note = "Formatted in canonical 8-4-4-4-12 hyphenated hex; known encoder UUIDs include x264 and x265.",
    spec = media_standards::H264_V15,
    syntax = "Annex D.1",
    semantics = "Annex D.2",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = semantics)
)]
#[wire_transient(
    encoder_info,
    local,
    doc = "Private UTF-8 encoder parameter string emitted by x264 or x265 after its unregistered SEI UUID.",
    note = "Non-normative encoder metadata; preview is capped to 192 bytes while preserving the full raw span."
)]
struct UserData;

pub(super) fn registered(c: &mut SeiReader<'_>) -> WireCodecResult<()> {
    let f = UserData::F;
    match c.u8_bits(f.itu_t_t35_country_code, 8)? {
        0xff => {
            c.u8_bits(f.itu_t_t35_country_code_extension_byte, 8)?;
        }
        // US provider codes are 16 bits. Do not apply the ATSC layout to
        // other T.35 payloads such as dynamic HDR metadata.
        0xb5 if c.has_bits(16) => {
            if c.u16_bits(f.itu_t_t35_provider_code, 16)? == 0x0031
                && c.u32_bits(f.user_identifier, 32)? == u32::from_be_bytes(*b"GA94")
                && c.u8_bits(f.user_data_type_code, 8)? == 3
            {
                c.scope(f.cc_data, captions)?;
            }
        }
        _ => {}
    }
    Ok(())
}

// ATSC A/53 Part 4, captioning data. Each 3-byte construct remains
// addressable whether or not it carries valid caption data.
fn captions(c: &mut SeiReader<'_>) -> WireCodecResult<()> {
    let f = UserData::F;
    c.bit(f.reserved)?;
    c.bit(f.process_cc_data_flag)?;
    c.bit(f.additional_data_flag)?;
    let count = c.u32_bits(f.cc_count, 5)?;
    c.u8_bits(f.reserved_byte, 8)?;
    for i in 0..count {
        c.scope_indexed(f.cc_construct, i, |c| -> WireCodecResult<()> {
            marker(c, 5)?;
            c.bit(f.cc_valid)?;
            c.bits(f.cc_type, 2)?;
            c.u8_bits(f.cc_data_1, 8)?;
            c.u8_bits(f.cc_data_2, 8)?;
            Ok(())
        })?;
    }
    marker(c, 8)
}

fn marker(c: &mut SeiReader<'_>, bits: u32) -> WireCodecResult<()> {
    c.try_map_bits(UserData::F.marker_bits, bits, |v| {
        (v == (1 << bits) - 1)
            .then_some(())
            .ok_or(WireCodecError::InvalidData("invalid ATSC caption marker"))
    })
}

pub(super) fn unregistered(c: &mut SeiReader<'_>, size: u32) -> WireCodecResult<()> {
    const X264: u128 = 0xdc45e9bd_e6d9_48b7_962c_d820d923eeef;
    const X265: u128 = 0x2ca2de09_b517_47db_bb55_a4fe7fc2fc4e;
    let f = UserData::F;
    let uuid = c.byte_field(
        f.uuid_iso_iec_11578,
        |source| {
            let hi = u128::from(source.read_bits(64)?);
            Ok((hi << 64) | u128::from(source.read_bits(64)?))
        },
        |&id, _| {
            let text = format!(
                "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
                id >> 96,
                (id >> 80) & 0xffff,
                (id >> 64) & 0xffff,
                (id >> 48) & 0xffff,
                id & 0xffff_ffff_ffff
            );
            let encoder = match id {
                X264 => Some("x264".into()),
                X265 => Some("x265".into()),
                _ => None,
            };
            (SyntaxValue::Text(text.into()), encoder)
        },
    )?;
    // The UUID, not printable-looking bytes, identifies encoder metadata.
    // Cap the preview and keep the original range, including any terminating
    // NUL and emulation prevention bytes. Never allocate by declared length.
    if matches!(uuid, X264 | X265) && size > 16 {
        c.byte_field(
            f.encoder_info,
            |source| {
                let len = size - 16;
                let preview = source.read_bytes_vec(len.min(192) as usize)?;
                skip_bytes(source, len - preview.len() as u32)?;
                Ok(preview)
            },
            |bytes, span| {
                let (range, _) = byte_range(&(), span);
                let preview = bytes.strip_suffix(&[0]).unwrap_or(bytes);
                let text = std::str::from_utf8(preview)
                    .ok()
                    .filter(|s| !s.is_empty() && !s.contains(char::is_control))
                    .map(|s| {
                        if size - 16 > bytes.len() as u32 {
                            format!("{s}…").into()
                        } else {
                            s.to_owned().into()
                        }
                    });
                (range, text)
            },
        )?;
    }
    Ok(())
}
