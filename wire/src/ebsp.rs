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
}
