//! Frame boundaries, parameter references and resolved header syntax (AV2 §§5.18–5.19).

mod codes;
mod continuation;
mod filters;
mod group;
mod info;
mod intra;
mod key;
mod motion;
mod obu;
mod parameters;
mod quantization;
mod references;
mod restoration;
mod snapshot;

pub use codes::Av2Subexp;
pub use continuation::{Av2Continuation, Av2ContinuationContext};
pub use filters::{Av2Ccso, Av2CcsoParameters, Av2CcsoPlane, Av2Cdef, Av2CdefStrength, Av2Gdf};
pub use group::{Av2Tile, Av2TileGroup};
pub use info::{Av2FrameContext, Av2FrameInfo, Av2Output};
pub use intra::Av2IntraHeader;
pub use key::{Av2Deblocking, Av2FrameTools};
pub use motion::{
    Av2GlobalModel, Av2GlobalMotion, Av2InterpolationFilter, Av2Motion, Av2Prediction,
    Av2TipFilter, Av2TipMotion,
};
pub(crate) use obu::same_layer;
pub use obu::{Av2FrameObu, Av2ObuContext, Av2ObuContexts};
pub use parameters::Av2FrameParameters;
pub use quantization::{
    Av2DeltaQ, Av2MatrixLevels, Av2Quantization, Av2SegmentQuantization, Av2SegmentSource,
    Av2Segmentation,
};
pub use references::{Av2FrameSources, Av2ReferenceSources};
pub(crate) use references::{NUM_REF_FRAMES, OutputTransition, leading};
#[cfg(feature = "decode")]
pub(crate) use references::{REFS_PER_FRAME, distance as relative_distance};
pub use restoration::{
    Av2Restoration, Av2RestorationPlane, Av2RestorationType, Av2WienerClass, Av2WienerMatch,
};
pub use snapshot::Av2ReferenceSnapshot;

use crate::{
    errors::Av2CodecResult,
    obu::Av2ObuType,
    seq::{Av2Segment, bounded_uvlc, sequence_id},
};
use wire_codec::{BitCursor, WireSchema};

pub(crate) const MAX_MFH_NUM: u8 = 16;

/// Syntax state for one §7.6 stream. Only a completed picture may replace
/// reference slots. Unknown history (e.g. a mid-stream join) is distinct from
/// a known, empty reference map at the beginning of a coded video sequence.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Av2ReferenceState {
    slots: [Option<ReferencePicture>; references::NUM_REF_FRAMES],
    known: u16,
    open_refresh: Option<OpenRefresh>,
    // Only the assembler can establish that an older physical declaration
    // still belongs to this stream after the X labels have been reassigned.
    layers: Option<ParameterLayers>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParameterLayers {
    current: u8,
    sequence: u8,
    multi: Option<u8>,
}

impl ParameterLayers {
    fn new(
        h: crate::obu::Av2ObuHeader,
        seq: &crate::obu::Av2Obu,
        mfh: Option<&crate::obu::Av2Obu>,
    ) -> Self {
        let current = h.xlayer_id();
        Self {
            current,
            sequence: seq.header().xlayer_id(),
            multi: mfh
                .map(|m| m.header().xlayer_id())
                .filter(|&x| x != current),
        }
    }

    fn permitted(self, bound: Option<Self>) -> bool {
        if self.current != self.sequence || self.multi.is_some() {
            bound == Some(self)
        } else {
            bound.is_none_or(|previous| previous.current == self.current)
        }
    }
}

/// While leading frames are being decoded, remember what will still be
/// available at the first regular frame. Long-term identifiers use up to 7 bits.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct OpenRefresh {
    refreshed: u16,
    // A §7.3.9.1 prefix supplies keys, not pre-entry inter pictures.
    // §7.4.4 tests each OLK independently. A slot overwritten after that
    // OLK can never represent the same reconstruction again, even if the
    // replacement is assigned the very same long-term identifier.
    declared: [u128; crate::seq::MAX_NUM_MLAYERS as usize],
    surviving: [u16; crate::seq::MAX_NUM_MLAYERS as usize],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReferencePicture {
    size: (u32, u32),
    color: Option<crate::content::Av2Color>,
    order_hint: i32,
    long_term_id: Option<u8>,
    identity: u8,
    header: crate::obu::Av2ObuHeader,
    shown: bool,
    showable: bool,
    scaled_prediction: bool,
    inter: bool,
    quantization: quantization::ReferenceQuantization,
    ref_count: u8,
    restricted_refs: u8,
    filter_classes: [u8; 3],
    ccso_sizes: [Option<u8>; 3],
}

struct FrameToolsInput<'a> {
    seq: &'a crate::seq::Av2SequenceHeader,
    mfh: Option<&'a Av2MultiFrameHeader>,
    size: (u32, u32),
    tiles: &'a crate::seq::Av2TileInfo,
    kind: Av2ObuType,
    intra: bool,
    references: &'a [ReferencePicture],
    has_primary: bool,
    delta_warp: bool,
}

impl FrameToolsInput<'_> {
    fn is_switch(&self) -> bool {
        matches!(self.kind, Av2ObuType::Switch | Av2ObuType::RasFrame)
    }

    fn is_inter(&self) -> bool {
        !self.intra && !self.is_switch()
    }

    fn sb(&self) -> u32 {
        self.seq.frame_superblock_size(self.intra)
    }

    fn chroma(&self) -> bool {
        self.seq.prefix.chroma_format_idc != crate::seq::Av2ChromaFormat::Monochrome
    }

    fn planes(&self) -> usize {
        if self.chroma() { 3 } else { 1 }
    }
}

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
