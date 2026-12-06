//! RFC 9204 QPACK zero-dynamic-table (`MAX_TABLE_CAPACITY = 0`) encoder/decoder
//! with RFC 7541 Appendix B canonical Huffman decoding for HTTP/3 Extended CONNECT.

use tokio_util::bytes::{Buf, BufMut};

use crate::errors::{MoqFormatError, MoqFormatResult};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeaderField {
    pub name: String,
    pub value: String,
}

impl HeaderField {
    pub fn new(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
        }
    }
}

/// Read an RFC 7541 §5.1 prefix integer from `slice`.
fn read_prefix_int(slice: &mut &[u8], prefix_bits: u8, first_byte: u8) -> MoqFormatResult<u64> {
    let mask = ((1u16 << prefix_bits) - 1) as u8;
    let mut value = u64::from(first_byte & mask);
    if value < u64::from(mask) {
        return Ok(value);
    }
    let mut shift = 0u32;
    loop {
        if slice.is_empty() {
            return Err(MoqFormatError::WebTransportFraming(
                "truncated QPACK prefix integer".to_owned(),
            ));
        }
        let b = slice[0];
        slice.advance(1);
        value = value
            .checked_add(u64::from(b & 0x7F) << shift)
            .ok_or_else(|| {
                MoqFormatError::WebTransportFraming("QPACK prefix integer overflow".to_owned())
            })?;
        if (b & 0x80) == 0 {
            return Ok(value);
        }
        shift += 7;
        if shift > 56 {
            return Err(MoqFormatError::WebTransportFraming(
                "QPACK prefix integer shift overflow".to_owned(),
            ));
        }
    }
}

fn write_prefix_int<B: BufMut>(buf: &mut B, prefix_bits: u8, flags: u8, mut value: u64) {
    let mask = (1u64 << prefix_bits) - 1;
    if value < mask {
        buf.put_u8(flags | (value as u8));
        return;
    }
    buf.put_u8(flags | (mask as u8));
    value -= mask;
    while value >= 128 {
        buf.put_u8(((value & 0x7F) as u8) | 0x80);
        value >>= 7;
    }
    buf.put_u8(value as u8);
}

fn read_qpack_string(
    slice: &mut &[u8],
    huffman_bit_mask: u8,
    len_prefix_bits: u8,
) -> MoqFormatResult<String> {
    if slice.is_empty() {
        return Err(MoqFormatError::WebTransportFraming(
            "truncated QPACK string header".to_owned(),
        ));
    }
    let first = slice[0];
    slice.advance(1);
    let is_huffman = (first & huffman_bit_mask) != 0;
    let len = read_prefix_int(slice, len_prefix_bits, first)? as usize;
    if slice.len() < len {
        return Err(MoqFormatError::WebTransportFraming(
            "truncated QPACK string body".to_owned(),
        ));
    }
    let raw = &slice[..len];
    slice.advance(len);
    let bytes = if is_huffman {
        huffman_decode(raw)?
    } else {
        raw.to_vec()
    };
    String::from_utf8(bytes).map_err(|e| {
        MoqFormatError::WebTransportFraming(format!("invalid UTF-8 in QPACK header: {e}"))
    })
}

fn write_literal_plain_str<B: BufMut>(buf: &mut B, flags: u8, len_prefix_bits: u8, s: &str) {
    let bytes = s.as_bytes();
    write_prefix_int(buf, len_prefix_bits, flags, bytes.len() as u64);
    buf.put_slice(bytes);
}

/// Encode a stateless QPACK Field Section (`Required Insert Count = 0`, `Base = 0`).
pub fn encode_qpack_headers<B: BufMut>(headers: &[HeaderField], buf: &mut B) {
    // Prefix: Required Insert Count = 0, Delta Base = 0
    buf.put_u8(0x00);
    buf.put_u8(0x00);

    for h in headers {
        if h.name == ":status" && h.value == "200" {
            // Static table index 25 (:status = 200): 0b11_011001 = 0xD9
            buf.put_u8(0xC0 | 25);
        } else if h.name == ":method" && h.value == "CONNECT" {
            // Static table index 15 (:method = CONNECT): 0b11_001111 = 0xCF
            buf.put_u8(0xC0 | 15);
        } else if h.name == ":scheme" && h.value == "https" {
            // Static table index 23 (:scheme = https): 0b11_010111 = 0xD7
            buf.put_u8(0xC0 | 23);
        } else {
            // Literal Field Line With Literal Name (`0b001_0_0_xxx`, N=0, H_name=0, 3-bit name len)
            let lower_name = h.name.to_ascii_lowercase();
            write_literal_plain_str(buf, 0x20, 3, &lower_name);
            write_literal_plain_str(buf, 0x00, 7, &h.value);
        }
    }
}

/// Decode a stateless QPACK Field Section (`Required Insert Count == 0`).
pub fn decode_qpack_headers(mut slice: &[u8]) -> MoqFormatResult<Vec<HeaderField>> {
    if slice.len() < 2 {
        return Err(MoqFormatError::WebTransportFraming(
            "QPACK header block shorter than 2-byte prefix".to_owned(),
        ));
    }
    let b0 = slice[0];
    slice.advance(1);
    let req_insert_count = read_prefix_int(&mut slice, 8, b0)?;
    if req_insert_count != 0 {
        return Err(MoqFormatError::WebTransportFraming(format!(
            "dynamic QPACK table disallowed (Required Insert Count = {req_insert_count})"
        )));
    }
    if slice.is_empty() {
        return Err(MoqFormatError::WebTransportFraming(
            "missing QPACK Delta Base byte".to_owned(),
        ));
    }
    let b1 = slice[0];
    slice.advance(1);
    let _delta_base = read_prefix_int(&mut slice, 7, b1)?;

    let mut out = Vec::new();
    while !slice.is_empty() {
        let first = slice[0];
        if (first & 0x80) != 0 {
            // Indexed Field Line: `1_T_xxxxxx`
            slice.advance(1);
            if (first & 0x40) == 0 {
                return Err(MoqFormatError::WebTransportFraming(
                    "dynamic table reference in Indexed Field Line".to_owned(),
                ));
            }
            let idx = read_prefix_int(&mut slice, 6, first)? as usize;
            let (name, val) = static_table_entry(idx).ok_or_else(|| {
                MoqFormatError::WebTransportFraming(format!("invalid QPACK static index {idx}"))
            })?;
            out.push(HeaderField::new(name, val));
        } else if (first & 0x40) != 0 {
            // Literal Field Line With Name Reference: `01_N_T_xxxx`
            slice.advance(1);
            if (first & 0x10) == 0 {
                return Err(MoqFormatError::WebTransportFraming(
                    "dynamic table reference in Literal With Name Reference".to_owned(),
                ));
            }
            let idx = read_prefix_int(&mut slice, 4, first)? as usize;
            let (name, _) = static_table_entry(idx).ok_or_else(|| {
                MoqFormatError::WebTransportFraming(format!("invalid QPACK static index {idx}"))
            })?;
            let val = read_qpack_string(&mut slice, 0x80, 7)?;
            out.push(HeaderField::new(name, val));
        } else if (first & 0x20) != 0 {
            // Literal Field Line With Literal Name: `001_N_H_xxx`
            let name = read_qpack_string(&mut slice, 0x08, 3)?;
            let val = read_qpack_string(&mut slice, 0x80, 7)?;
            out.push(HeaderField::new(name, val));
        } else {
            return Err(MoqFormatError::WebTransportFraming(format!(
                "unsupported dynamic QPACK representation byte {first:#x}"
            )));
        }
    }
    Ok(out)
}

/// Complete RFC 9204 Appendix A QPACK Static Table (`0..=98`).
fn static_table_entry(index: usize) -> Option<(&'static str, &'static str)> {
    const TABLE: &[(&str, &str)] = &[
        (":authority", ""),
        (":path", "/"),
        ("age", "0"),
        ("content-disposition", ""),
        ("content-length", "0"),
        ("cookie", ""),
        ("date", ""),
        ("etag", ""),
        ("if-modified-since", ""),
        ("if-none-match", ""),
        ("last-modified", ""),
        ("link", ""),
        ("location", ""),
        ("referer", ""),
        ("set-cookie", ""),
        (":method", "CONNECT"),
        (":method", "DELETE"),
        (":method", "GET"),
        (":method", "HEAD"),
        (":method", "OPTIONS"),
        (":method", "POST"),
        (":method", "PUT"),
        (":scheme", "http"),
        (":scheme", "https"),
        (":status", "103"),
        (":status", "200"),
        (":status", "304"),
        (":status", "404"),
        (":status", "503"),
        ("accept", "*/*"),
        ("accept", "application/dns-message"),
        ("accept-encoding", "gzip, deflate, br"),
        ("accept-ranges", "bytes"),
        ("access-control-allow-headers", "cache-control"),
        ("access-control-allow-headers", "content-type"),
        ("access-control-allow-origin", "*"),
        ("cache-control", "max-age=0"),
        ("cache-control", "max-age=2592000"),
        ("cache-control", "max-age=604800"),
        ("cache-control", "no-cache"),
        ("cache-control", "no-store"),
        ("cache-control", "public, max-age=31536000"),
        ("content-encoding", "br"),
        ("content-encoding", "gzip"),
        ("content-type", "application/dns-message"),
        ("content-type", "application/javascript"),
        ("content-type", "application/json"),
        ("content-type", "application/x-www-form-urlencoded"),
        ("content-type", "image/gif"),
        ("content-type", "image/jpeg"),
        ("content-type", "image/png"),
        ("content-type", "text/css"),
        ("content-type", "text/html; charset=utf-8"),
        ("content-type", "text/plain"),
        ("content-type", "text/plain;charset=utf-8"),
        ("range", "bytes=0-"),
        ("strict-transport-security", "max-age=31536000"),
        (
            "strict-transport-security",
            "max-age=31536000; includesubdomains",
        ),
        (
            "strict-transport-security",
            "max-age=31536000; includesubdomains; preload",
        ),
        ("vary", "accept-encoding"),
        ("vary", "origin"),
        ("x-content-type-options", "nosniff"),
        ("x-xss-protection", "1; mode=block"),
        (":status", "100"),
        (":status", "204"),
        (":status", "206"),
        (":status", "302"),
        (":status", "400"),
        (":status", "403"),
        (":status", "421"),
        (":status", "425"),
        (":status", "500"),
        ("accept-language", ""),
        ("access-control-allow-credentials", "FALSE"),
        ("access-control-allow-credentials", "TRUE"),
        ("access-control-allow-headers", "*"),
        ("access-control-allow-methods", "get"),
        ("access-control-allow-methods", "get, post, options"),
        ("access-control-allow-methods", "options"),
        ("access-control-expose-headers", "content-length"),
        ("access-control-request-headers", "content-type"),
        ("access-control-request-method", "get"),
        ("access-control-request-method", "post"),
        ("alt-svc", "clear"),
        ("authorization", ""),
        (
            "content-security-policy",
            "script-src 'none'; object-src 'none'; base-uri 'none'",
        ),
        ("early-data", "1"),
        ("expect-ct", ""),
        ("forwarded", ""),
        ("if-range", ""),
        ("origin", ""),
        ("purpose", "prefetch"),
        ("server", ""),
        ("timing-allow-origin", "*"),
        ("upgrade-insecure-requests", "1"),
        ("user-agent", ""),
        ("x-forwarded-for", ""),
        ("x-frame-options", "deny"),
        ("x-frame-options", "sameorigin"),
    ];
    TABLE.get(index).copied()
}

/// RFC 7541 Appendix B canonical Huffman table `(code, bit_len)` for symbols `0..=256` (`256` = EOS).
const HUFFMAN_CODES: [(u32, u8); 257] = [
    (0x1ff8, 13),
    (0x7fffd8, 23),
    (0xfffffe2, 28),
    (0xfffffe3, 28),
    (0xfffffe4, 28),
    (0xfffffe5, 28),
    (0xfffffe6, 28),
    (0xfffffe7, 28),
    (0xfffffe8, 28),
    (0xffffea, 24),
    (0x3ffffffc, 30),
    (0xfffffe9, 28),
    (0xfffffea, 28),
    (0x3ffffffd, 30),
    (0xfffffeb, 28),
    (0xfffffec, 28),
    (0xfffffed, 28),
    (0xfffffee, 28),
    (0xfffffef, 28),
    (0xffffff0, 28),
    (0xffffff1, 28),
    (0xffffff2, 28),
    (0x3ffffffe, 30),
    (0xffffff3, 28),
    (0xffffff4, 28),
    (0xffffff5, 28),
    (0xffffff6, 28),
    (0xffffff7, 28),
    (0xffffff8, 28),
    (0xffffff9, 28),
    (0xffffffa, 28),
    (0xffffffb, 28),
    (0x14, 6),
    (0x3f8, 10),
    (0x3f9, 10),
    (0xffa, 12),
    (0x1ff9, 13),
    (0x15, 6),
    (0xf8, 8),
    (0x7fa, 11),
    (0x3fa, 10),
    (0x3fb, 10),
    (0xf9, 8),
    (0x7fb, 11),
    (0xfa, 8),
    (0x16, 6),
    (0x17, 6),
    (0x18, 6),
    (0x0, 5),
    (0x1, 5),
    (0x2, 5),
    (0x19, 6),
    (0x1a, 6),
    (0x1b, 6),
    (0x1c, 6),
    (0x1d, 6),
    (0x1e, 6),
    (0x1f, 6),
    (0x5c, 7),
    (0xfb, 8),
    (0x7ffc, 15),
    (0x20, 6),
    (0xffb, 12),
    (0x3fc, 10),
    (0x1ffa, 13),
    (0x21, 6),
    (0x5d, 7),
    (0x5e, 7),
    (0x5f, 7),
    (0x60, 7),
    (0x61, 7),
    (0x62, 7),
    (0x63, 7),
    (0x64, 7),
    (0x65, 7),
    (0x66, 7),
    (0x67, 7),
    (0x68, 7),
    (0x69, 7),
    (0x6a, 7),
    (0x6b, 7),
    (0x6c, 7),
    (0x6d, 7),
    (0x6e, 7),
    (0x6f, 7),
    (0x70, 7),
    (0x71, 7),
    (0x72, 7),
    (0xfc, 8),
    (0x73, 7),
    (0xfd, 8),
    (0x1ffb, 13),
    (0x7fff0, 19),
    (0x1ffc, 13),
    (0x3ffc, 14),
    (0x22, 6),
    (0x7ffd, 15),
    (0x3, 5),
    (0x23, 6),
    (0x4, 5),
    (0x24, 6),
    (0x5, 5),
    (0x25, 6),
    (0x26, 6),
    (0x27, 6),
    (0x6, 5),
    (0x74, 7),
    (0x75, 7),
    (0x28, 6),
    (0x29, 6),
    (0x2a, 6),
    (0x7, 5),
    (0x2b, 6),
    (0x76, 7),
    (0x2c, 6),
    (0x8, 5),
    (0x9, 5),
    (0x2d, 6),
    (0x77, 7),
    (0x78, 7),
    (0x79, 7),
    (0x7a, 7),
    (0x7b, 7),
    (0x7ffe, 15),
    (0x7fc, 11),
    (0x3ffd, 14),
    (0x1ffd, 13),
    (0xffffffc, 28),
    (0xfffe6, 20),
    (0x3fffd2, 22),
    (0xfffe7, 20),
    (0xfffe8, 20),
    (0x3fffd3, 22),
    (0x3fffd4, 22),
    (0x3fffd5, 22),
    (0x7fffd9, 23),
    (0x3fffd6, 22),
    (0x7fffda, 23),
    (0x7fffdb, 23),
    (0x7fffdc, 23),
    (0x7fffdd, 23),
    (0x7fffde, 23),
    (0xffffeb, 24),
    (0x7fffdf, 23),
    (0xffffec, 24),
    (0xffffed, 24),
    (0x3fffd7, 22),
    (0x7fffe0, 23),
    (0xffffee, 24),
    (0x7fffe1, 23),
    (0x7fffe2, 23),
    (0x7fffe3, 23),
    (0x7fffe4, 23),
    (0x1fffdc, 21),
    (0x3fffd8, 22),
    (0x7fffe5, 23),
    (0x3fffd9, 22),
    (0x7fffe6, 23),
    (0x7fffe7, 23),
    (0xffffef, 24),
    (0x3fffda, 22),
    (0x1fffdd, 21),
    (0xfffe9, 20),
    (0x3fffdb, 22),
    (0x3fffdc, 22),
    (0x7fffe8, 23),
    (0x7fffe9, 23),
    (0x1fffde, 21),
    (0x7fffea, 23),
    (0x3fffdd, 22),
    (0x3fffde, 22),
    (0xfffff0, 24),
    (0x1fffdf, 21),
    (0x3fffdf, 22),
    (0x7fffeb, 23),
    (0x7fffec, 23),
    (0x1fffe0, 21),
    (0x1fffe1, 21),
    (0x3fffe0, 22),
    (0x1fffe2, 21),
    (0x7fffed, 23),
    (0x3fffe1, 22),
    (0x7fffee, 23),
    (0x7fffef, 23),
    (0xfffea, 20),
    (0x3fffe2, 22),
    (0x3fffe3, 22),
    (0x3fffe4, 22),
    (0x7ffff0, 23),
    (0x3fffe5, 22),
    (0x3fffe6, 22),
    (0x7ffff1, 23),
    (0x3ffffe0, 26),
    (0x3ffffe1, 26),
    (0xfffeb, 20),
    (0x7fff1, 19),
    (0x3fffe7, 22),
    (0x7ffff2, 23),
    (0x3fffe8, 22),
    (0x1ffffec, 25),
    (0x3ffffe2, 26),
    (0x3ffffe3, 26),
    (0x3ffffe4, 26),
    (0x7ffffde, 27),
    (0x7ffffdf, 27),
    (0x3ffffe5, 26),
    (0xfffff1, 24),
    (0x1ffffed, 25),
    (0x7fff2, 19),
    (0x1fffe3, 21),
    (0x3ffffe6, 26),
    (0x7ffffe0, 27),
    (0x7ffffe1, 27),
    (0x3ffffe7, 26),
    (0x7ffffe2, 27),
    (0xfffff2, 24),
    (0x1fffe4, 21),
    (0x1fffe5, 21),
    (0x3ffffe8, 26),
    (0x3ffffe9, 26),
    (0xffffffd, 28),
    (0x7ffffe3, 27),
    (0x7ffffe4, 27),
    (0x7ffffe5, 27),
    (0xfffec, 20),
    (0xfffff3, 24),
    (0xfffed, 20),
    (0x1fffe6, 21),
    (0x3fffe9, 22),
    (0x1fffe7, 21),
    (0x1fffe8, 21),
    (0x7ffff3, 23),
    (0x3fffea, 22),
    (0x3fffeb, 22),
    (0x1ffffee, 25),
    (0x1ffffef, 25),
    (0xfffff4, 24),
    (0xfffff5, 24),
    (0x3ffffea, 26),
    (0x7ffff4, 23),
    (0x3ffffeb, 26),
    (0x7ffffe6, 27),
    (0x3ffffec, 26),
    (0x3ffffed, 26),
    (0x7ffffe7, 27),
    (0x7ffffe8, 27),
    (0x7ffffe9, 27),
    (0x7ffffea, 27),
    (0x7ffffeb, 27),
    (0xffffffe, 28),
    (0x7ffffec, 27),
    (0x7ffffed, 27),
    (0x7ffffee, 27),
    (0x7ffffef, 27),
    (0x7fffff0, 27),
    (0x3ffffee, 26),
    (0x3fffffff, 30), // EOS (256)
];

fn huffman_decode(input: &[u8]) -> MoqFormatResult<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 2);
    let mut acc: u64 = 0;
    let mut acc_bits: u8 = 0;

    for &byte in input {
        acc = (acc << 8) | u64::from(byte);
        acc_bits += 8;

        while acc_bits >= 5 {
            let mut matched = false;
            for (sym, &(code, clen)) in HUFFMAN_CODES.iter().enumerate() {
                if acc_bits >= clen {
                    let shift = acc_bits - clen;
                    let candidate = ((acc >> shift) & ((1u64 << clen) - 1)) as u32;
                    if candidate == code {
                        if sym == 256 {
                            return Err(MoqFormatError::WebTransportFraming(
                                "EOS symbol inside Huffman string".to_owned(),
                            ));
                        }
                        out.push(sym as u8);
                        acc_bits -= clen;
                        acc &= (1u64 << acc_bits) - 1;
                        matched = true;
                        break;
                    }
                }
            }
            if !matched {
                if acc_bits >= 30 {
                    return Err(MoqFormatError::WebTransportFraming(
                        "invalid Huffman code sequence".to_owned(),
                    ));
                }
                break;
            }
        }
    }

    if acc_bits > 7 {
        return Err(MoqFormatError::WebTransportFraming(
            "Huffman trailing bits > 7".to_owned(),
        ));
    }
    if acc_bits > 0 {
        let pad_mask = (1u64 << acc_bits) - 1;
        if (acc & pad_mask) != pad_mask {
            return Err(MoqFormatError::WebTransportFraming(
                "non-1s Huffman EOS padding".to_owned(),
            ));
        }
    }
    Ok(out)
}
