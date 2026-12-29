//! AV2 §5.19 continuation syntax when the tile grid is known and the
//! continuation does not contain a repeated frame header.

use crate::{
    errors::{Av2CodecError, Av2CodecResult},
    frame::Av2FrameHeaderPrefix,
    obu::{Av2Obu, Av2ObuType},
    seq::Av2TileGrid,
};
use wire_codec::{BitCursor, ByteCursor, StructSchema, WireInspectWith, WireSchema};

/// Physical continuation fields. The first group and copied headers require
/// the end position of the full frame header before these fields can be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_continuation", spec = media_standards::AV2, syntax = "5.19", semantics = "6.18")]
#[wire_scope(
    tile_group_obu,
    doc = "Continuation of a frame with a fixed tile grid."
)]
pub struct Av2Continuation {
    /// Group header. This form has no frame header copy.
    #[wire(domain = Structure)]
    pub prefix: Av2FrameHeaderPrefix,
    /// Signals explicit start and end tiles. Required to be set for a continuation.
    #[wire(domain = Flag)]
    pub tile_start_and_end_present_flag: bool,
    /// First tile number, inclusive.
    #[wire(domain = Numeric)]
    pub tg_start: u16,
    /// Final tile number, inclusive.
    #[wire(domain = Numeric)]
    pub tg_end: u16,
}

impl WireInspectWith<(Av2ObuType, Av2TileGrid)> for Av2Continuation {
    type Error = Av2CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        (kind, grid): (Av2ObuType, Av2TileGrid),
    ) -> Av2CodecResult<Self> {
        if !kind.is_tile_group() || grid.tile_count() <= 1 {
            return Err(Av2CodecError::invalid(
                "continuation_obu_type",
                kind.as_u8(),
            ));
        }
        let f = Self::F;
        Av2Obu::bounded_prefix(c, f.tile_group_obu, |b| {
            let prefix = b.scope(f.prefix, |b| Av2FrameHeaderPrefix::parse(b, kind))?;
            if prefix.frame_header_present_flag != Some(false) {
                return Err(Av2CodecError::invalid("frame_header_present_flag", true));
            }
            let tile_start_and_end_present_flag =
                b.try_map_bit(f.tile_start_and_end_present_flag, |flag| {
                    flag.then_some(true).ok_or_else(|| {
                        Av2CodecError::invalid("tile_start_and_end_present_flag", flag)
                    })
                })?;
            let width = grid.index_bits();
            let tg_start = b.try_map_bits(f.tg_start, width, |tile| {
                if tile == 0 || tile >= u64::from(grid.tile_count()) {
                    return Err(Av2CodecError::invalid("tg_start", tile));
                }
                Ok(tile as u16)
            })?;
            let tg_end = b.try_map_bits(f.tg_end, width, |tile| {
                if tile < u64::from(tg_start) || tile >= u64::from(grid.tile_count()) {
                    return Err(Av2CodecError::invalid("tg_end", tile));
                }
                Ok(tile as u16)
            })?;
            Ok(Self {
                prefix,
                tile_start_and_end_present_flag,
                tg_start,
                tg_end,
            })
        })
    }
}
