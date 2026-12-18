//! User data fields common to AVC and HEVC. Dispatch only on registered
//! identifiers. Unrecognised bytes stay visible in the enclosing payload.

use wire_codec::{BitCursor, BitRead, SyntaxValue, WireCodecError, WireCodecResult, WireSchema};

use super::{SeiReader, byte_range, skip_bytes};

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
#[wire_transient(uuid_iso_iec_11578)]
#[wire_transient(encoder_info)]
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
