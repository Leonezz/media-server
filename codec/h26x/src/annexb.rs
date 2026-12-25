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
    doc = "Byte-stream NAL unit framing (Annex B) shared by AVC and HEVC.",
    spec = media_standards::H264_V15,
    syntax = "Annex B.1.1",
    semantics = "Annex B.1.2",
    reference(spec = media_standards::H265_V10, clause = "Annex B.2.1", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex B.2.2", role = semantics)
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
    note = "Must be non-empty; parsed by the codec-specific AVC or HEVC NAL unit grammar.",
    reference(spec = media_standards::H264_V15, clause = "7.3.1", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "7.3.1.1", role = syntax)
)]
#[wire_transient(
    trailing_zero_8bits,
    doc = "Zero-valued padding bytes following the NAL unit before the next start code or end of stream.",
    note = "Each byte must be 0x00.",
    constraint = "Annex B.1.2",
    reference(spec = media_standards::H265_V10, clause = "Annex B.2.2", role = constraint)
)]
pub struct AnnexB;

impl AnnexB {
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
pub fn find_annexb_nalu_ranges(data: &[u8]) -> Vec<(Range<usize>, Range<usize>)> {
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut active_sc = None;
    let mut record = |packet: Range<usize>| {
        let payload = AnnexB::payload_range(&data[packet.clone()]);
        let nalu = packet.start + payload.start..packet.start + payload.end;
        out.push((packet, nalu));
    };

    while i + 3 <= data.len() {
        let len = start_code_len(&data[i..]);
        if len > 0 {
            if let Some(start) = active_sc {
                record(start..i);
            }
            active_sc = Some(i);
            i += len;
        } else {
            i += 1;
        }
    }

    if !data.is_empty() {
        record(active_sc.unwrap_or(0)..data.len());
    }

    out
}
