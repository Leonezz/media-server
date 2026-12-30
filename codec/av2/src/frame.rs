//! Frame boundaries, parameter references and resolved header syntax (AV2 §§5.18–5.19).

mod continuation;
pub use continuation::Av2Continuation;
mod info;
mod intra;
mod key;
pub use intra::Av2IntraHeader;
pub use key::{Av2Deblocking, Av2KeyFrameTail};
mod parameters;
pub use info::{Av2FrameContext, Av2FrameInfo, Av2Output};
pub use parameters::Av2FrameParameters;

use crate::{
    errors::Av2CodecResult,
    obu::Av2ObuType,
    seq::{Av2Segment, bounded_uvlc, sequence_id},
};
use wire_codec::{BitCursor, WireSchema};

const MAX_MFH_NUM: u8 = 16;

/// The header association of one frame-bearing OBU. A repeated frame header in
/// a continuation copies the header bits from the first group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "frame_header_prefix", spec = media_standards::AV2, syntax = "5.18.2", semantics = "6.17.2")]
pub struct Av2FrameHeaderPrefix {
    /// Present only for a tile-group OBU. False denotes a continuation.
    #[wire(syntax = "5.19", semantics = "6.18", domain = Flag)]
    pub is_first_tile_group: Option<bool>,
    /// Only coded on continuations. True there identifies a bitwise header copy.
    #[wire(syntax = "5.19", semantics = "6.18", domain = Flag)]
    pub frame_header_present_flag: Option<bool>,
    /// Multi-frame header reference. Zero selects a direct sequence reference, including for bridges.
    #[wire(domain = Identifier)]
    pub cur_mfh_id: Option<u8>,
    /// Direct sequence reference, signalled only when the multi-frame header ID is zero.
    #[wire(domain = Identifier)]
    pub seq_header_id_in_frame_header: Option<u8>,
}

impl Av2FrameHeaderPrefix {
    pub const fn starts_frame(&self) -> bool {
        !matches!(self.is_first_tile_group, Some(false))
    }

    pub(crate) fn parse<B: BitCursor>(b: &mut B, kind: Av2ObuType) -> Av2CodecResult<Self> {
        let f = Self::F;
        let is_first_tile_group = if kind.is_tile_group() {
            Some(b.bit(f.is_first_tile_group)?)
        } else {
            None
        };
        if is_first_tile_group == Some(false) {
            return Ok(Self {
                is_first_tile_group,
                frame_header_present_flag: Some(b.bit(f.frame_header_present_flag)?),
                cur_mfh_id: None,
                seq_header_id_in_frame_header: None,
            });
        }
        Self::references(b, kind, is_first_tile_group)
    }

    fn references<B: BitCursor>(
        b: &mut B,
        kind: Av2ObuType,
        is_first_tile_group: Option<bool>,
    ) -> Av2CodecResult<Self> {
        let f = Self::F;
        let id = if kind == Av2ObuType::BridgeFrame {
            0
        } else {
            bounded_uvlc(b, f.cur_mfh_id, "cur_mfh_id", u32::from(MAX_MFH_NUM - 1))? as u8
        };
        let seq_header_id_in_frame_header = if id == 0 {
            Some(sequence_id(
                b,
                f.seq_header_id_in_frame_header,
                "seq_header_id_in_frame_header",
            )?)
        } else {
            None
        };
        Ok(Self {
            is_first_tile_group,
            frame_header_present_flag: (is_first_tile_group == Some(false)).then_some(true),
            cur_mfh_id: Some(id),
            seq_header_id_in_frame_header,
        })
    }
}

/// Explicit dimensions for frames that select a multi-frame header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "mfh_frame_size", spec = media_standards::AV2, syntax = "5.7", semantics = "6.7")]
pub struct Av2MultiFrameSize {
    /// Width field length minus one.
    #[wire(domain = Numeric)]
    pub mfh_frame_width_bits_minus_1: u8,
    /// Height field length minus one.
    #[wire(domain = Numeric)]
    pub mfh_frame_height_bits_minus_1: u8,
    /// Overridden width minus one, in luma samples.
    #[wire(domain = Numeric)]
    pub mfh_frame_width_minus_1: u16,
    /// Overridden height minus one, in luma samples.
    #[wire(domain = Numeric)]
    pub mfh_frame_height_minus_1: u16,
}

impl Av2MultiFrameSize {
    fn parse<B: BitCursor>(b: &mut B) -> Av2CodecResult<Self> {
        let f = Self::F;
        let width = b.u8_bits(f.mfh_frame_width_bits_minus_1, 4)?;
        let height = b.u8_bits(f.mfh_frame_height_bits_minus_1, 4)?;
        Ok(Self {
            mfh_frame_width_bits_minus_1: width,
            mfh_frame_height_bits_minus_1: height,
            mfh_frame_width_minus_1: b.u16_bits(f.mfh_frame_width_minus_1, u32::from(width) + 1)?,
            mfh_frame_height_minus_1: b
                .u16_bits(f.mfh_frame_height_minus_1, u32::from(height) + 1)?,
        })
    }
}

/// Shared frame parameters selected by a nonzero cur_mfh_id.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "multi_frame_header_obu", spec = media_standards::AV2, syntax = "5.7", semantics = "6.7")]
#[wire_transient(
    mfh_frame_size_present_flag,
    domain = Flag,
    doc = "Presence of an explicit frame size."
)]
#[wire_transient(
    mfh_deblocking_filter_update,
    domain = Flag,
    doc = "Presence of plane and direction deblocking flags."
)]
#[wire_scope(filter, doc = "One plane and direction combination.")]
#[wire_transient(
    mfh_seg_info_present_flag,
    domain = Flag,
    doc = "Presence of a multi-frame segment table."
)]
#[wire_transient(
    mfh_ext_seg_flag,
    domain = Flag,
    doc = "Select sixteen segment rows when set or eight when clear."
)]
pub struct Av2MultiFrameHeader {
    /// Referenced sequence header.
    #[wire(domain = Identifier)]
    pub mfh_seq_header_id: u8,
    /// Multi-frame identifier minus one.
    #[wire(domain = Identifier)]
    pub mfh_id_minus_1: u8,
    /// Optional dimensions overriding those in the sequence header.
    #[wire(domain = Structure)]
    pub frame_size: Option<Av2MultiFrameSize>,
    /// Enable deblocking for the indexed direction or plane in vertical Y, horizontal Y, U, V order.
    #[wire(domain = Flag)]
    pub mfh_apply_deblocking_filter: Option<[bool; 4]>,
    /// Allow the signalled segment table to change in individual frames.
    #[wire(domain = Flag)]
    pub mfh_allow_seg_info_change: bool,
    /// Optional segment features. The extended form has sixteen rows.
    #[wire(rename = "seg_info", domain = Structure)]
    pub segments: Vec<Av2Segment>,
}

impl Av2MultiFrameHeader {
    pub(crate) fn parse<B: BitCursor>(b: &mut B) -> Av2CodecResult<Self> {
        let f = Self::F;
        let mfh_seq_header_id = sequence_id(b, f.mfh_seq_header_id, "mfh_seq_header_id")?;
        let mfh_id_minus_1 = bounded_uvlc(
            b,
            f.mfh_id_minus_1,
            "mfh_id_minus_1",
            u32::from(MAX_MFH_NUM - 2),
        )? as u8;
        let frame_size = if b.bit(f.mfh_frame_size_present_flag)? {
            Some(b.scope(f.frame_size, Av2MultiFrameSize::parse)?)
        } else {
            None
        };
        let mfh_apply_deblocking_filter = if b.bit(f.mfh_deblocking_filter_update)? {
            let mut enabled = [false; 4];
            for (index, slot) in enabled.iter_mut().enumerate() {
                *slot = b.scope_indexed(f.filter, index as u32, |b| {
                    b.bit(f.mfh_apply_deblocking_filter)
                })?;
            }
            Some(enabled)
        } else {
            None
        };
        let (mfh_allow_seg_info_change, segments) = if b.bit(f.mfh_seg_info_present_flag)? {
            let extended = b.bit(f.mfh_ext_seg_flag)?;
            (
                b.bit(f.mfh_allow_seg_info_change)?,
                Av2Segment::parse_rows(b, f.segments, extended)?,
            )
        } else {
            (false, Vec::new())
        };
        Ok(Self {
            mfh_seq_header_id,
            mfh_id_minus_1,
            frame_size,
            mfh_apply_deblocking_filter,
            mfh_allow_seg_info_change,
            segments,
        })
    }
}
