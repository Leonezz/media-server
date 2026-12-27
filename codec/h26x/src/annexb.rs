//! Byte ranges and wire inspection for Annex B elementary streams.

use std::ops::Range;

use wire_codec::{
    ByteCursor, StructSchema, WireCodecError, WireCodecResult, WireInspectWith, WireSchema,
};

/// How a codec's picture boundary detector associates a NAL with its neighbours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NalPlacement {
    Start,
    AfterPrefix,
    SamePicture,
}

#[derive(WireSchema)]
#[wire(
    name = "annex_b",
    doc = "Byte-stream NAL unit framing (Annex B) shared by AVC, HEVC and VVC.",
    spec = media_standards::H264_V15,
    syntax = "Annex B.1.1",
    semantics = "Annex B.1.2",
    reference(spec = media_standards::H265_V10, clause = "Annex B.2.1", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex B.2.2", role = semantics),
    reference(spec = media_standards::H266_V4, clause = "Annex B.2.1", role = syntax),
    reference(spec = media_standards::H266_V4, clause = "Annex B.2.2", role = semantics)
)]
#[wire_transient(
    start_code,
    hex,
    doc = "3-byte (0x000001) or 4-byte (0x00000001) Annex B start code prefix.",
    note = "Optional leading zero_byte followed by start_code_prefix_one_3bytes (0x000001)."
)]
#[wire_transient(
    payload,
    doc = "Escaped NAL unit bytes (EBSP) excluding the start code and trailing zero bytes.",
    note = "Must be non-empty. Parsed by the codec-specific AVC, HEVC or VVC NAL unit grammar.",
    reference(spec = media_standards::H264_V15, clause = "7.3.1", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "7.3.1.1", role = syntax),
    reference(spec = media_standards::H266_V4, clause = "7.3.1.1", role = syntax)
)]
#[wire_transient(
    trailing_zero_8bits,
    doc = "Zero-valued padding bytes following the NAL unit before the next start code or end of stream.",
    note = "Each byte must be 0x00.",
    constraint = "Annex B.1.2",
    reference(spec = media_standards::H265_V10, clause = "Annex B.2.2", role = constraint),
    reference(spec = media_standards::H266_V4, clause = "Annex B.2.2", role = constraint)
)]
pub struct AnnexB;

impl AnnexB {
    /// Allow leading_zero_8bits before the first start code, but no junk or bare NAL.
    pub fn has_prefix(mut data: &[u8]) -> bool {
        while let [0, 0, 0, 0, ..] = data {
            data = &data[1..];
        }
        start_code_len(data) != 0
    }

    /// The NAL excludes Annex B framing at both ends. Keep bare NALs as-is.
    pub fn payload_range(packet: &[u8]) -> Range<usize> {
        let start = start_code_len(packet);
        let end = if start == 0 {
            packet.len()
        } else {
            packet.iter().rposition(|&b| b != 0).unwrap() + 1
        };
        start..end
    }
}

impl WireInspectWith<Range<usize>> for AnnexB {
    type Error = WireCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, payload: Range<usize>) -> WireCodecResult<Self> {
        if payload.start != 0 {
            c.bytes(Self::F.start_code, payload.start)?;
        }
        c.bytes(Self::F.payload, payload.len())?;
        if c.has_remaining() {
            c.remaining_bytes(Self::F.trailing_zero_8bits);
        }
        if payload.is_empty() {
            return Err(WireCodecError::InvalidData("missing Annex B NAL unit"));
        }
        Ok(Self)
    }
}

/// Number of prefix bytes at the beginning of a NAL, or zero for a bare unit.
pub fn start_code_len(data: &[u8]) -> usize {
    match data {
        [0, 0, 0, 1, ..] => 4,
        [0, 0, 1, ..] => 3,
        _ => 0,
    }
}

/// Return (packet, NAL) ranges in source coordinates. The packet includes the
/// start code and any trailing_zero_8bits, so export retains the original wire bytes.
/// Scanning is lazy so probes can stop before indexing an entire recording.
/// Without a start code the input is treated as one bare NAL, as for explicit
/// elementary stream input. Callers inferring framing must check the prefix.
pub fn find_annexb_nalu_ranges(data: &[u8]) -> impl Iterator<Item = (Range<usize>, Range<usize>)> {
    let mut offset = 0;
    let mut starts = std::iter::from_fn(move || {
        while offset + 3 <= data.len() {
            let start = offset;
            let len = start_code_len(&data[start..]);
            offset += len.max(1);
            if len != 0 {
                return Some(start);
            }
        }
        None
    });
    let mut next = starts.next().or_else(|| (!data.is_empty()).then_some(0));
    std::iter::from_fn(move || {
        let start = next?;
        next = starts.next();
        let packet = start..next.unwrap_or(data.len());
        let payload = AnnexB::payload_range(&data[packet.clone()]);
        Some((packet, start + payload.start..start + payload.end))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
