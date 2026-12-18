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
#[wire(name = "annex_b")]
#[wire_transient(start_code, hex)]
#[wire_transient(payload)]
#[wire_transient(trailing_zero_8bits)]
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
