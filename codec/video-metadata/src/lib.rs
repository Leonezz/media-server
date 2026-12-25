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
#[wire_transient(itu_t_t35_country_code, hex)]
#[wire_transient(itu_t_t35_country_code_extension_byte, hex)]
#[wire_transient(itu_t_t35_provider_code, hex)]
#[wire_transient(user_identifier, fourcc)]
#[wire_transient(user_data_type_code, hex)]
#[wire_scope(cc_data)]
#[wire_transient(reserved)]
#[wire_transient(process_cc_data_flag)]
#[wire_transient(additional_data_flag)]
#[wire_transient(cc_count)]
#[wire_transient(reserved_byte, hex)]
#[wire_scope(cc_construct)]
#[wire_transient(marker_bits, binary)]
#[wire_transient(cc_valid)]
#[wire_transient(cc_type)]
#[wire_transient(cc_data_1, hex)]
#[wire_transient(cc_data_2, hex)]
#[wire_transient(provider_oriented_code, hex)]
#[wire_transient(application_identifier)]
#[wire_scope(hdr10_plus)]
#[wire_scope(dolby_vision)]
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
                if c.u16_bits(f.provider_oriented_code, 16)? == 1
                    && c.u8_bits(f.application_identifier, 8)? == 4 =>
            {
                if let Some(data) = c.scope(f.hdr10_plus, hdr10plus::decode)? {
                    return Ok(RegisteredData::Hdr10Plus(data));
                }
            }
            0x003b if c.u32_bits(f.provider_oriented_code, 32)? == 0x800 => {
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
