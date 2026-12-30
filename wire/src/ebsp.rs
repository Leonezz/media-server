use std::borrow::Cow;

use bytes::{BufMut, Bytes, BytesMut};

/// Return the physical offset of the first missing or malformed emulation
/// prevention byte in an AVC / HEVC EBSP, excluding Annex B framing.
/// Callers checking a prefix must include one byte of lookahead.
pub fn invalid_escape(body: &[u8]) -> Option<usize> {
    let mut zeros = 0;
    for (i, &v) in body.iter().enumerate() {
        if zeros == 2 && (v < 3 || (v == 3 && body.get(i + 1).is_none_or(|&next| next > 3))) {
            return Some(i);
        }
        zeros = if v == 0 { zeros + 1 } else { 0 };
    }
    None
}

/// Check whether a raw RBSP byte slice requires ITU-T H.264 / H.265 `0x00 0x00 0x03`
/// emulation-prevention escaping (`00 00 00`, `00 00 01`, `00 00 02`, or `00 00 03`).
#[inline]
pub fn needs_ebsp_escaping(rbsp: &[u8]) -> bool {
    let mut zeros = 0u8;
    for &b in rbsp {
        if zeros == 2 && b <= 0x03 {
            return true;
        }
        zeros = if b == 0 {
            zeros.saturating_add(1).min(2)
        } else {
            0
        };
    }
    false
}

/// Check whether an EBSP byte slice contains any `0x00 0x00 0x03` emulation-prevention bytes.
#[inline]
pub fn has_emulation_prevention(ebsp: &[u8]) -> bool {
    let mut zeros = 0u8;
    for &b in ebsp {
        if zeros == 2 && b == 0x03 {
            return true;
        }
        zeros = if b == 0 {
            zeros.saturating_add(1).min(2)
        } else {
            0
        };
    }
    false
}

/// Escape RBSP bytes into wire-ready EBSP bytes by inserting `0x03` before `0x00..=0x03`
/// whenever preceded by two consecutive zero bytes (`0x00 0x00`).
pub fn escape_rbsp_to_ebsp_into(rbsp: &[u8], dst: &mut BytesMut) {
    dst.reserve(rbsp.len() + (rbsp.len() >> 6));
    let mut zeros = 0u8;
    for &b in rbsp {
        if zeros == 2 && b <= 0x03 {
            dst.put_u8(0x03);
            zeros = 0;
        }
        dst.put_u8(b);
        zeros = if b == 0 {
            zeros.saturating_add(1).min(2)
        } else {
            0
        };
    }
}

/// Convert RBSP bytes into EBSP [`Bytes`], avoiding extra copies when no escaping is required.
pub fn rbsp_vec_to_ebsp_bytes(rbsp: Vec<u8>) -> Bytes {
    if !needs_ebsp_escaping(&rbsp) {
        return Bytes::from(rbsp);
    }
    let mut dst = BytesMut::with_capacity(rbsp.len() + 8);
    escape_rbsp_to_ebsp_into(&rbsp, &mut dst);
    dst.freeze()
}

/// Strip `0x00 0x00 0x03` emulation-prevention bytes from EBSP into RBSP, returning
/// `Cow::Borrowed` with zero allocation when none are present.
pub fn unescape_ebsp_to_rbsp(ebsp: &[u8]) -> Cow<'_, [u8]> {
    if !has_emulation_prevention(ebsp) {
        return Cow::Borrowed(ebsp);
    }
    let mut out = Vec::with_capacity(ebsp.len());
    let mut zeros = 0u8;
    for &b in ebsp {
        if zeros == 2 && b == 0x03 {
            zeros = 0;
            continue;
        }
        out.push(b);
        zeros = if b == 0 {
            zeros.saturating_add(1).min(2)
        } else {
            0
        };
    }
    Cow::Owned(out)
}

/// Look for a stop bit in a partial byte and the remaining escaped input.
/// For more_rbsp_data(), the next logical bit must precede that stop bit.
pub(crate) fn rbsp_has_one(
    current: u8,
    bits_left: u8,
    unread: &[u8],
    mut zeros: u8,
    after_first: bool,
) -> bool {
    let available = bits_left.saturating_sub(u8::from(after_first));
    if current.trailing_zeros() < u32::from(available) {
        return true;
    }
    let mut skip = after_first && bits_left == 0;
    for &byte in unread {
        if zeros == 2 && byte == 0x03 {
            zeros = 0;
            continue;
        }
        if byte & (u8::MAX >> u8::from(skip)) != 0 {
            return true;
        }
        skip = false;
        zeros = if byte == 0 { (zeros + 1).min(2) } else { 0 };
    }
    false
}

/// Offsets relative to the unread bytes. The zero run may start in the
/// previously fetched (and possibly only partially consumed) byte.
pub(crate) fn rbsp_escape_offsets(
    unread: &[u8],
    mut zeros: u8,
) -> impl Iterator<Item = usize> + '_ {
    unread.iter().enumerate().filter_map(move |(i, &byte)| {
        let escape = zeros == 2 && byte == 0x03;
        zeros = if byte == 0 { (zeros + 1).min(2) } else { 0 };
        escape.then_some(i)
    })
}

/// Count the unread logical bits without allocating or advancing the source.
pub(crate) fn remaining_rbsp_bits(
    unread: &[u8],
    zeros: u8,
    bits_left: u8,
) -> crate::WireCodecResult<u32> {
    let bytes = unread.len() - rbsp_escape_offsets(unread, zeros).count();
    let max = (u32::MAX / 8) as usize;
    if bytes > max {
        return Err(crate::WireCodecError::LengthOverflow { value: bytes, max });
    }
    Ok((bytes as u32) * 8 + u32::from(bits_left))
}

/// First nonconforming payload byte in a bounded NAL EBSP (H.266 §7.4.2.1).
/// This opt-in check is independent of the tolerant RBSP readers. Exclude
/// the NAL header and any Annex B framing padding from the input. A terminal
/// 00 00 03 is permitted to protect the last cabac_zero_word.
pub fn invalid_nal_ebsp_byte(payload: &[u8]) -> Option<usize> {
    for (i, triplet) in payload.windows(3).enumerate() {
        match triplet {
            [0, 0, 0..=2] => return Some(i + 2),
            [0, 0, 3] if payload.get(i + 3).is_some_and(|&next| next > 3) => return Some(i + 3),
            _ => {}
        }
    }
    if payload.last() == Some(&0) {
        return Some(payload.len() - 1);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_escape_reports_the_offending_byte_in_the_original_ebsp() {
        for end in 0..=3 {
            assert_eq!(invalid_escape(&[9, 0, 0, 3, end]), None);
            if end < 3 {
                assert_eq!(invalid_escape(&[9, 0, 0, end]), Some(3));
            }
        }
        assert_eq!(invalid_escape(&[0, 0, 3]), Some(2));
        assert_eq!(invalid_escape(&[0, 0, 3, 4]), Some(2));
        assert_eq!(invalid_escape(&[0, 0, 3, 0, 0, 2]), Some(5));
    }

    #[test]
    fn strict_nal_check_reports_the_first_bad_wire_octet_only_when_requested() {
        assert_eq!(invalid_nal_ebsp_byte(&[]), None);
        for suffix in 0..=2 {
            assert_eq!(invalid_nal_ebsp_byte(&[9, 0, 0, suffix, 0x80]), Some(3));
        }
        for suffix in 0..=3 {
            assert_eq!(invalid_nal_ebsp_byte(&[9, 0, 0, 3, suffix, 0x80]), None);
        }
        assert_eq!(invalid_nal_ebsp_byte(&[0, 0, 3, 4]), Some(3));
        assert_eq!(invalid_nal_ebsp_byte(&[0x80, 0]), Some(1));
        assert_eq!(invalid_nal_ebsp_byte(&[0x80, 0, 0, 3]), None);
        assert_eq!(&*unescape_ebsp_to_rbsp(&[0, 0, 3, 4]), &[0, 0, 4]);
    }
}
