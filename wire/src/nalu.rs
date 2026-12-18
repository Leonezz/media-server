use bytes::{Buf, Bytes};

use crate::{
    byte_reader::ByteReader,
    byte_writer::ByteWriter,
    errors::{WireCodecError, WireCodecResult},
};

/// Wire packaging format for H.264 (AVC) and H.265 (HEVC) NAL unit streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NaluPackaging {
    /// ITU-T Annex-B byte stream (`0x00 0x00 0x01` or `0x00 0x00 0x00 0x01` start codes).
    AnnexB { four_byte_start_code: bool },
    /// ISO/IEC 14496-15 AVCC / HVCC length-prefixed format (`len_bytes` in `{1, 2, 3, 4}`).
    LengthPrefixed { len_bytes: u8 },
}

/// Split an Annex-B byte buffer into zero-copy NAL unit [`Bytes`] slices (`00 00 01` and
/// `00 00 00 01` start codes), stripping trailing zero padding prior to subsequent start codes
/// and preserving the final NAL unit at the end of `data`.
pub fn split_annexb_nalus(data: Bytes) -> Vec<Bytes> {
    let slice = &data[..];
    let len = slice.len();
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut nal_start: Option<usize> = None;

    while i + 3 <= len {
        let is_sc3 = slice[i] == 0 && slice[i + 1] == 0 && slice[i + 2] == 1;
        let is_sc4 = i + 4 <= len
            && slice[i] == 0
            && slice[i + 1] == 0
            && slice[i + 2] == 0
            && slice[i + 3] == 1;

        if is_sc4 || is_sc3 {
            if let Some(start) = nal_start
                && start < i
            {
                out.push(data.slice(start..i));
            }
            let sc_len = if is_sc4 { 4 } else { 3 };
            i += sc_len;
            nal_start = Some(i);
        } else {
            i += 1;
        }
    }

    if let Some(start) = nal_start {
        if start < len {
            out.push(data.slice(start..len));
        }
    } else if !data.is_empty() {
        // Raw single NAL unit without leading start code
        out.push(data);
    }

    out
}

fn validate_length_width(width: u8) -> WireCodecResult<()> {
    if !matches!(width, 1..=4) {
        return Err(WireCodecError::InvalidData(
            "NALU length prefix size must be 1, 2, 3, or 4 bytes",
        ));
    }
    Ok(())
}

/// A malformed empty unit consumes its prefix. Inspectors can continue at
/// the next boundary, while strict decoders propagate the same error.
pub fn read_nalu_length<B: Buf + Clone>(
    reader: &mut ByteReader<B>,
    width: u8,
) -> WireCodecResult<usize> {
    validate_length_width(width)?;
    let len = reader.read_uint_be(usize::from(width))? as usize;
    if len == 0 {
        return Err(WireCodecError::InvalidData("zero-length NAL unit"));
    }
    Ok(len)
}

/// Split an AVCC / HVCC length-prefixed byte stream into zero-copy NAL unit slices.
pub fn split_length_prefixed_nalus<B: Buf + Clone>(
    reader: &mut ByteReader<B>,
    len_bytes: u8,
) -> WireCodecResult<Vec<Bytes>> {
    validate_length_width(len_bytes)?;
    let mut out = Vec::new();
    while !reader.is_empty() {
        let len = read_nalu_length(reader, len_bytes)?;
        out.push(reader.read_bytes(len)?);
    }
    Ok(out)
}

#[inline]
pub fn write_annexb_start_code(writer: &mut ByteWriter<'_>, four_byte: bool) {
    if four_byte {
        writer.write_slice(&[0x00, 0x00, 0x00, 0x01]);
    } else {
        writer.write_slice(&[0x00, 0x00, 0x01]);
    }
}

#[inline]
pub fn write_length_prefixed_bytes(
    writer: &mut ByteWriter<'_>,
    payload: &[u8],
    len_bytes: u8,
) -> WireCodecResult<()> {
    validate_length_width(len_bytes)?;
    writer.write_uint_be(len_bytes as usize, payload.len() as u64)?;
    writer.write_slice(payload);
    Ok(())
}
