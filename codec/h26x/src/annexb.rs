//! Byte ranges and wire inspection for Annex B elementary streams.

use std::ops::Range;

use wire_codec::{
    ByteCursor, StructSchema, WireCodecError, WireCodecResult, WireInspect, WireSchema,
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
pub struct AnnexB;

impl WireInspect for AnnexB {
    type Error = WireCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> WireCodecResult<Self> {
        let mut prefix = [0; 4];
        let n = c.peek_up_to(&mut prefix);
        let len = start_code_len(&prefix[..n]);
        // Accept a bare NAL with no start code.
        if len != 0 {
            c.bytes(Self::F.start_code, len)?;
        }
        c.bytes(Self::F.payload, c.remaining().max(1))?;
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

/// Returns `(start_code_range, nalu_payload_range)` pairs for every Annex-B NALU in `data`.
pub fn find_annexb_nalu_ranges(data: &[u8]) -> Vec<(Range<usize>, Range<usize>)> {
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut active_sc: Option<(usize, usize)> = None;

    while i + 3 <= data.len() {
        let len = start_code_len(&data[i..]);
        if len > 0 {
            if let Some((sc_start, nalu_start)) = active_sc {
                out.push((sc_start..nalu_start, nalu_start..i));
            }
            active_sc = Some((i, i + len));
            i += len;
        } else {
            i += 1;
        }
    }

    if let Some((sc_start, nalu_start)) = active_sc {
        out.push((sc_start..nalu_start, nalu_start..data.len()));
    } else if out.is_empty() && !data.is_empty() {
        out.push((0..0, 0..data.len()));
    }

    out
}
