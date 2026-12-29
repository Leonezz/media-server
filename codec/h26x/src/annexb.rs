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
    domain = Fixed,
    hex,
    doc = "3-byte (0x000001) or 4-byte (0x00000001) Annex B start code prefix.",
    note = "Optional leading zero_byte followed by start_code_prefix_one_3bytes (0x000001)."
)]
#[wire_transient(
    payload,
    domain = Structure,
    doc = "Escaped NAL unit bytes (EBSP) excluding the start code and trailing zero bytes.",
    note = "Must be non-empty. Parsed by the codec-specific AVC, HEVC or VVC NAL unit grammar.",
    reference(spec = media_standards::H264_V15, clause = "7.3.1", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "7.3.1.1", role = syntax),
    reference(spec = media_standards::H266_V4, clause = "7.3.1.1", role = syntax)
)]
#[wire_transient(
    trailing_zero_8bits,
    domain = Reserved,
    doc = "Zero-valued padding bytes following the NAL unit before the next start code or end of stream.",
    note = "Each byte must be 0x00.",
    constraint = "Annex B.1.2",
    reference(spec = media_standards::H265_V10, clause = "Annex B.2.2", role = constraint),
    reference(spec = media_standards::H266_V4, clause = "Annex B.2.2", role = constraint)
)]
pub struct AnnexB;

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
