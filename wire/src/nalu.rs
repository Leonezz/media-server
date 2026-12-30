use std::ops::Range;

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

/// ITU-T H.264 and H.265 Annex B.2. Allow leading_zero_8bits before
/// the first prefix, while rejecting junk and bare NALs in framing probes.
pub fn has_annexb_prefix(mut data: &[u8]) -> bool {
    while let [0, 0, 0, 0, ..] = data {
        data = &data[1..];
    }
    start_code_len(data) != 0
}

/// NAL range within a single packet. Bare NALs have no Annex B padding.
pub fn annexb_payload_range(packet: &[u8]) -> Range<usize> {
    let start = start_code_len(packet);
    let mut end = packet.len();
    if start != 0 {
        while end > start && packet[end - 1] == 0 {
            end -= 1;
        }
    }
    start..end
}

/// Number of prefix bytes at the beginning of a NAL, or zero for a bare unit.
pub fn start_code_len(data: &[u8]) -> usize {
    match data {
        [0, 0, 0, 1, ..] => 4,
        [0, 0, 1, ..] => 3,
        _ => 0,
    }
}

// Keep a partial prefix at the end of an incremental buffer. A complete
// start code can be committed as soon as its final byte is present.
fn next_start_code(data: &[u8], offset: &mut usize) -> Option<usize> {
    while data.len().saturating_sub(*offset) >= 3 {
        let start = *offset;
        let len = start_code_len(&data[start..]);
        if len != 0 {
            *offset += len;
            return Some(start);
        }
        if data.len() - start == 3 && data[start..] == [0; 3] {
            break;
        }
        *offset += 1;
    }
    None
}

/// H.264, H.265 and H.266 Annex B packet boundaries on a growing input.
/// Keep the entire unconsumed prefix on `None` and drop exactly the returned
/// number of bytes on `Some`. A new scanner starts a new byte stream.
/// The caller bounds the buffer and validates the framing with its codec.
#[derive(Debug, Default)]
pub struct AnnexBScanner {
    offset: usize,
    started: bool,
}

impl AnnexBScanner {
    /// The first packet also contains any bytes before the first start code.
    /// Only pass `eof` at a real end of input. The final packet has no delimiter.
    pub fn packet_len(&mut self, data: &[u8], eof: bool) -> Option<usize> {
        if !self.started {
            self.started = next_start_code(data, &mut self.offset).is_some();
        }
        if self.started
            && let Some(end) = next_start_code(data, &mut self.offset)
        {
            self.offset -= end;
            return Some(end);
        }
        if eof && !data.is_empty() {
            *self = Self::default();
            return Some(data.len());
        }
        None
    }
}

/// Return (packet, NAL) ranges in source coordinates. The packet includes the
/// start code and any trailing_zero_8bits, so export retains the original wire bytes.
/// Scanning is lazy so probes can stop before indexing an entire recording.
/// Without a start code the input is treated as one bare NAL, as for explicit
/// elementary stream input. Callers inferring framing must check the prefix.
pub fn find_annexb_nalu_ranges(data: &[u8]) -> impl Iterator<Item = (Range<usize>, Range<usize>)> {
    let mut offset = 0;
    let mut starts = std::iter::from_fn(move || next_start_code(data, &mut offset));
    let mut next = starts.next().or_else(|| (!data.is_empty()).then_some(0));
    std::iter::from_fn(move || {
        let start = next?;
        next = starts.next();
        let packet = start..next.unwrap_or(data.len());
        let payload = annexb_payload_range(&data[packet.clone()]);
        Some((packet, start + payload.start..start + payload.end))
    })
}

/// Zero-copy nonempty NAL payloads. The range iterator retains empty
/// packets and padding separately for strict decoders and inspection.
pub fn split_annexb_nalus(data: Bytes) -> Vec<Bytes> {
    find_annexb_nalu_ranges(&data)
        .filter(|(_, payload)| !payload.is_empty())
        .map(|(_, payload)| data.slice(payload))
        .collect()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annex_b_packets_survive_every_split_without_swallowing_partial_prefixes() {
        for data in [
            &[][..],
            &[8],
            &[0, 0, 0],
            &[0, 0, 1],
            &[0, 0, 0, 1, 0, 0, 1],
            &[
                0, 0, 0, 0, 1, 8, 0, 0, 3, 1, 0, 0, 0, 0, 0, 1, 9, 0, 0, 1, 7, 0,
            ],
            &[5, 0, 0, 1, 8, 0, 0, 0, 1, 2, 0, 0, 0, 1],
        ] {
            let expected: Vec<_> = find_annexb_nalu_ranges(data).map(|(p, _)| p.end).collect();
            for chunk in 1..=data.len() + 1 {
                let mut scanner = AnnexBScanner::default();
                let mut ends = Vec::new();
                let mut start = 0;
                for stop in (0..data.len()).step_by(chunk).chain([data.len()]) {
                    while let Some(len) = scanner.packet_len(&data[start..stop], false) {
                        start += len;
                        ends.push(start);
                    }
                }
                assert_eq!(scanner.packet_len(&data[start..], false), None);
                if let Some(len) = scanner.packet_len(&data[start..], true) {
                    ends.push(start + len);
                }
                assert_eq!(ends, expected, "{data:?} chunks of {chunk}");
            }
        }
    }

    #[test]
    fn packet_and_payload_ranges_preserve_framing_and_bare_units() {
        let ranges = |data: &[u8]| find_annexb_nalu_ranges(data).collect::<Vec<_>>();
        assert_eq!(ranges(&[]), []);
        assert_eq!(ranges(&[9, 0x10, 0]), [(0..3, 0..3)]);
        assert_eq!(
            ranges(&[9, 0, 0, 0, 1, 6, 0, 0, 3, 1, 0, 0, 0, 0, 1, 0, 0, 1, 9, 0]),
            [(1..11, 5..10), (11..15, 15..15), (15..20, 18..19)]
        );
    }

    #[test]
    fn split_strips_only_annex_b_padding_without_copying_or_losing_escapes() {
        let bare = Bytes::from_static(&[0x67, 0, 0]);
        assert!(!has_annexb_prefix(&bare));
        assert_eq!(split_annexb_nalus(bare.clone()), [bare]);
        let data = Bytes::from_static(&[
            0, 0, 0, 0, 1, 0x67, 0, 0, 3, 1, 0, 0, 0, 0, 0, 1, 0, 0, 1, 0x68, 0x80, 0, 0,
        ]);
        assert!(has_annexb_prefix(&data));
        let units = split_annexb_nalus(data.clone());
        assert_eq!(units, [data.slice(5..10), data.slice(19..21)]);
        assert_eq!(units[0].as_ptr(), data[5..].as_ptr());
        assert_eq!(units[1].as_ptr(), data[19..].as_ptr());
        assert!(split_annexb_nalus(Bytes::from_static(&[0, 0, 1, 0, 0])).is_empty());
    }
}
