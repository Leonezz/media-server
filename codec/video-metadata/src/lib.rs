//! Video metadata shared across codec envelopes. The caller bounds the
//! reader to one registered payload and retains any uninterpreted tail.
//! Country, provider and application identifiers all participate in dispatch.

pub mod dovi;
mod hdr10plus;

#[cfg(test)]
mod tests;

use wire_codec::{BitCursor, WireCodecError, WireCodecResult, WireSchema};

pub use hdr10plus::Hdr10Plus;

#[derive(WireSchema)]
#[wire(
    doc = "Registered ITU-T T.35 video data carrying captions or provider-specific HDR metadata.",
    spec = media_standards::ATSC_A53_4_2007,
    informative = "6.2.3",
    reference(spec = media_standards::ATSC_A72_1_2023, clause = "7.4.2", role = informative),
    reference(spec = media_standards::H264_V15, clause = "Annex D.1", role = informative),
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = informative),
    reference(spec = media_standards::H266_V4, clause = "Annex D.2.1", role = informative),
    reference(spec = media_standards::H274_V4, clause = "8.3", role = informative),
    reference(spec = media_standards::AV1, clause = "5.8.2", role = informative)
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
    reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = semantics),
    reference(spec = media_standards::H266_V4, clause = "Annex D.2.1", role = syntax),
    reference(spec = media_standards::H274_V4, clause = "8.3.1", role = syntax),
    reference(spec = media_standards::H274_V4, clause = "8.3.2", role = semantics),
    reference(spec = media_standards::AV1, clause = "5.8.2", role = syntax),
    reference(spec = media_standards::AV1, clause = "6.7.2", role = semantics)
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
    reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = semantics),
    reference(spec = media_standards::H266_V4, clause = "Annex D.2.1", role = syntax),
    reference(spec = media_standards::H274_V4, clause = "8.3.1", role = syntax),
    reference(spec = media_standards::H274_V4, clause = "8.3.2", role = semantics),
    reference(spec = media_standards::AV1, clause = "5.8.2", role = syntax),
    reference(spec = media_standards::AV1, clause = "6.7.2", role = semantics)
)]
#[wire_transient(
    itu_t_t35_provider_code,
    hex,
    spec = media_standards::T35_2000,
    semantics = "3.2",
    reference(spec = media_standards::SCTE_128_1_2013, clause = "8.1", role = syntax),
    reference(spec = media_standards::CTA_861_H, clause = "Annex S.2", role = syntax),
    reference(spec = media_standards::DOVI_AV1_3_5, role = syntax),
    doc = "Nationally assigned terminal provider code. The US registration uses two bytes.",
    note = "In the US registration space 0x0031 identifies ATSC, 0x003B Dolby and 0x003C the provider of HDR10+."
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
    hdr_provider_code,
    rename = "provider_oriented_code",
    id = "hdr_provider_code",
    hex,
    spec = media_standards::CTA_861_H,
    syntax = "Annex S.2",
    semantics = "Annex S.3",
    doc = "16-bit provider-specific code. Value 0x0001 precedes the HDR application identifier."
)]
#[wire_transient(
    dolby_provider_code,
    rename = "provider_oriented_code",
    id = "dolby_provider_code",
    hex,
    spec = media_standards::DOVI_AV1_3_5,
    doc = "32-bit provider-specific code. Value 0x00000800 identifies the Dolby Vision EMDF envelope."
)]
#[wire_transient(
    application_identifier,
    spec = media_standards::CTA_861_H,
    syntax = "Annex S.2",
    reference(spec = media_standards::SMPTE_ST_2094_40_2020, clause = "5", role = semantics),
    doc = "Application identifier selecting the dynamic metadata syntax. Value 4 identifies HDR10+."
)]
#[wire_scope(
    hdr10_plus,
    spec = media_standards::CTA_861_H,
    syntax = "Annex S.2",
    semantics = "Annex S.3",
    doc = "Dynamic colour volume metadata for application 4 following the registered identifiers."
)]
#[wire_scope(
    dolby_vision,
    spec = media_standards::DOVI_AV1_3_5,
    doc = "Dolby Vision metadata in an EMDF container following the registered Dolby identifiers."
)]
struct Registered;

/// Only claim a recognized application after parsing its required fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegisteredData {
    Captions,
    Hdr10Plus(Hdr10Plus),
    DolbyVision(dovi::RpuHeader),
    Other,
}

pub fn registered(c: &mut impl BitCursor) -> WireCodecResult<RegisteredData> {
    let f = Registered::F;
    match c.u8_bits(f.itu_t_t35_country_code, 8)? {
        0xff => {
            c.u8_bits(f.itu_t_t35_country_code_extension_byte, 8)?;
        }
        0xb5 => match c.u16_bits(f.itu_t_t35_provider_code, 16)? {
            0x0031
                if c.u32_bits(f.user_identifier, 32)? == u32::from_be_bytes(*b"GA94")
                    && c.u8_bits(f.user_data_type_code, 8)? == 3 =>
            {
                c.scope(f.cc_data, captions)?;
                return Ok(RegisteredData::Captions);
            }
            0x003c
                if c.u16_bits(f.hdr_provider_code, 16)? == 1
                    && c.u8_bits(f.application_identifier, 8)? == 4 =>
            {
                if let Some(data) = c.scope(f.hdr10_plus, hdr10plus::decode)? {
                    return Ok(RegisteredData::Hdr10Plus(data));
                }
            }
            0x003b if c.u32_bits(f.dolby_provider_code, 32)? == 0x800 => {
                return c
                    .scope(f.dolby_vision, dovi::emdf)
                    .map(RegisteredData::DolbyVision);
            }
            _ => {}
        },
        _ => {}
    }
    Ok(RegisteredData::Other)
}

// ATSC A/53 Part 4, captioning data. Each 3-byte construct remains
// addressable whether or not it carries valid caption data.
fn captions(c: &mut impl BitCursor) -> WireCodecResult<()> {
    let f = Registered::F;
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

fn marker(c: &mut impl BitCursor, bits: u32) -> WireCodecResult<()> {
    c.try_map_bits(Registered::F.marker_bits, bits, |v| {
        (v == (1 << bits) - 1)
            .then_some(())
            .ok_or(WireCodecError::InvalidData("invalid ATSC caption marker"))
    })
}
