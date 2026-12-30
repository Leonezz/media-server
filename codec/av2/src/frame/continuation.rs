//! Continuation groups are read against their actual first group (§5.19).
use wire_codec::{BitCursor, BitRead, ByteCursor, MsbBitReader, StructSchema, WireInspectWith};

use super::{Av2FrameHeaderPrefix, Av2FrameInfo, Av2TileGroup, group::MAX_HEADER_BYTES};
use crate::{
    assembly::Av2AssemblyError,
    errors::{Av2CodecError, Av2CodecResult},
    obu::Av2Obu,
};

/// Continuation range and group flags returned with the source OBU index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Av2Continuation {
    /// Group header. This form has no frame header copy.
    pub prefix: Av2FrameHeaderPrefix,
    /// Explicit start and end indices are required for a continuation.
    pub tile_start_and_end_present_flag: bool,
    /// First tile number, inclusive.
    pub tg_start: u16,
    /// Last tile number, inclusive.
    pub tg_end: u16,
}

/// Source of the repeated header and its exact bit count. The frame is read
/// once, from the first group. A copy cannot advance reference state again.
#[derive(Debug, Clone, Copy)]
pub struct Av2ContinuationContext<'a> {
    pub first: &'a Av2Obu,
    pub info: &'a Av2FrameInfo,
    /// Zero-based index in the frame. The group carrying the frame header is 0.
    pub group_index: usize,
    pub offset: usize,
}

impl WireInspectWith<Av2ContinuationContext<'_>> for Av2TileGroup {
    type Error = Av2CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        ctx: Av2ContinuationContext<'_>,
    ) -> Av2CodecResult<Self> {
        let kind = ctx.first.header().obu_type;
        let missing = || Av2CodecError::Assembly {
            offset: ctx.offset,
            problem: Av2AssemblyError::OrphanContinuation,
        };
        if !kind.is_tile_group()
            || !ctx.first.starts_frame()
            || ctx.first.frame_header() != Some(&ctx.info.prefix)
        {
            return Err(missing());
        }
        let tiles = ctx.info.tile_info.as_ref().ok_or_else(missing)?;
        let bits = ctx.info.header_bits().ok_or_else(missing)?;
        let previous = ctx
            .group_index
            .checked_sub(1)
            .and_then(|index| ctx.info.tile_groups.get(index))
            .ok_or_else(missing)?;
        let f = Self::F;
        let total = c.remaining();
        let mut group =
            c.msb_prefix::<MAX_HEADER_BYTES, _, _, Av2CodecError, _>(f.tile_group_obu, |b| {
                let prefix = b.scope(f.continuation_prefix, |b| {
                    let prefix = Av2FrameHeaderPrefix::parse(b, kind)?;
                    if prefix.starts_frame() {
                        return Err(
                            b.field_error(Av2FrameHeaderPrefix::F.is_first_tile_group, missing())
                        );
                    }
                    Ok(prefix)
                })?;
                if prefix.frame_header_present_flag == Some(true) {
                    b.scope(f.frame_header_copy, |b| {
                        let mut original = MsbBitReader::new(ctx.first.payload());
                        original.skip_bits(1)?; // is_first_tile_group is outside frame_header.
                        for i in 0..bits {
                            let expected = original.read_bit()?;
                            b.scope_indexed(f.copy_bit, i, |b| {
                                b.try_map_bit(f.header_bit, |value| {
                                    if value != expected {
                                        return Err(Av2CodecError::Assembly {
                                            offset: ctx.offset,
                                            problem: Av2AssemblyError::HeaderCopyMismatch,
                                        });
                                    }
                                    Ok(())
                                })
                            })?;
                        }
                        Ok::<_, Av2CodecError>(())
                    })?;
                }
                let group = Self::parse_header(b, tiles, Some(prefix), ctx.info.uses_bru())?;
                if previous.tg_end.checked_add(1) != Some(group.tg_start) {
                    return Err(b.field_error(
                        f.tg_start,
                        Av2CodecError::Assembly {
                            offset: ctx.offset,
                            problem: Av2AssemblyError::TileRange,
                        },
                    ));
                }
                Ok(group)
            })?;
        group.payload(c, total, tiles)?;
        Ok(group)
    }
}
