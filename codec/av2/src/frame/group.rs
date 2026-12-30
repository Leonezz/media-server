//! Tile group boundaries (§§5.19–5.20.1). Arithmetic decoding starts at
//! each independent payload range. Its bytes include the symbol exit padding.
use std::ops::Range;

use wire_codec::{BitCursor, ByteCursor, WireCodecError, WireSchema};

use super::{Av2Continuation, Av2FrameHeaderPrefix};
use crate::{
    errors::{Av2CodecError, Av2CodecResult},
    seq::Av2TileInfo,
};

// Bounded probe for a complete frame header plus tile-group header. The
// largest arrays are 64 x 64 BRU flags, 128 tile dimensions of at most
// 10 bits, 18 Wiener classes with at most 18 subexp taps of at most 10 bits,
// 3 x 72 CCSO offsets of at most 7 bits and 7 x 6 global motion symbols
// of at most 26 bits. The remaining scalar syntax fits in another 4 Ki bits.
pub(super) const MAX_HEADER_BYTES: usize = 4096;

/// Byte positions relative to the start of the containing OBU payload.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_tile", spec = media_standards::AV2, syntax = "5.20.1", semantics = "6.19.1")]
#[wire_transient(
    tile_size_minus_1,
    domain = Numeric,
    doc = "Byte count minus one, little endian. Absent for the last tile in a group."
)]
pub struct Av2Tile {
    /// Exact entropy-coded tile and exit padding, excluding the length field.
    #[wire(domain = Opaque)]
    pub data: Range<usize>,
}

impl Av2Tile {
    fn parse<C: ByteCursor>(
        c: &mut C,
        total: usize,
        width: Option<u8>,
        inactive: bool,
    ) -> Av2CodecResult<Self> {
        let f = Self::F;
        let size = if let Some(width) = width {
            let field = f.tile_size_minus_1;
            let minus_one = match width {
                1 => u32::from(c.u8(field)?),
                2 => u32::from(c.u16_le(field)?),
                3 => c.u24_le(field)?,
                4 => c.u32_le(field)?,
                _ => return Err(Av2CodecError::invalid("tile_size_bytes", width)),
            };
            (minus_one as usize).checked_add(1).ok_or_else(|| {
                c.field_error(
                    field,
                    Av2CodecError::invalid("tile_size_minus_1", minus_one),
                )
            })?
        } else {
            c.remaining()
        };
        let start = total - c.remaining();
        // §8.2.4: the exit marker can be followed by whole padding bytes.
        // An inactive BRU tile can have no symbols at all (§5.20.2.1), so
        // its first bit can be the marker. LR, GDF and CCSO syntax may still
        // precede it. Only the entropy decoder can check its exact position.
        let bytes = c.bytes(f.data, size.max(1))?;
        if !bytes
            .iter()
            .rposition(|&v| v != 0)
            .is_some_and(|i| inactive || i > 0 || bytes[i] != 0x80)
        {
            return Err(c.field_error(f.data, Av2CodecError::invalid("tile_data", size as u64)));
        }
        Ok(Self {
            data: start..start + size,
        })
    }
}

/// One completely delimited group. Tile ordinals follow raster order. A
/// continuation's tile byte positions are local to that continuation's OBU.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_tile_group", spec = media_standards::AV2, syntax = "5.19", semantics = "6.18")]
#[wire_scope(tile_group_obu, doc = "Header of one continuation OBU.")]
#[wire_scope(
    frame_header_copy,
    syntax = "5.18.1",
    doc = "Bit-for-bit copy of the first group's frame header."
)]
#[wire_scope(copy_bit, syntax = "5.18.1", doc = "A bit of the repeated header.")]
#[wire_transient(
    header_bit,
    domain = Contextual,
    syntax = "5.18.1",
    doc = "One bit that must match the corresponding original bit."
)]
#[wire_scope(
    alignment,
    syntax = "5.2.4",
    doc = "One alignment bit before the tile bytes."
)]
#[wire_transient(
    zero_bit,
    domain = Reserved,
    syntax = "5.2.4",
    doc = "Must be zero before the tile payload."
)]
#[wire_scope(tile, doc = "BRU decision for one tile.")]
pub struct Av2TileGroup {
    /// Continuation flags, absent on the first group whose prefix belongs to the frame.
    #[wire(domain = Structure)]
    pub continuation_prefix: Option<Av2FrameHeaderPrefix>,
    /// The group contains explicit start and end tile indices.
    #[wire(domain = Flag)]
    pub tile_start_and_end_present_flag: bool,
    /// Inclusive first tile number, in raster order.
    #[wire(domain = Numeric)]
    pub tg_start: u16,
    /// Inclusive last tile number, in raster order.
    #[wire(domain = Numeric)]
    pub tg_end: u16,
    /// BRU activity in group order. Empty when BRU is disabled.
    #[wire(domain = Flag)]
    pub bru_tile_active: Vec<bool>,
    /// Per-tile extents indexed in the wire tree by absolute frame tile number.
    #[wire(syntax = "5.20.1", semantics = "6.19.1", domain = Structure)]
    pub tiles: Vec<Av2Tile>,
}

impl Av2TileGroup {
    pub(super) fn parse_header<B: BitCursor>(
        b: &mut B,
        info: &Av2TileInfo,
        prefix: Option<Av2FrameHeaderPrefix>,
        bru: bool,
    ) -> Av2CodecResult<Self> {
        let f = Self::F;
        let grid = info.grid();
        let count = grid.tile_count();
        let first = prefix.is_none();
        if !first && count == 1 {
            return Err(Av2CodecError::invalid("tile_count", count));
        }
        let tile_start_and_end_present_flag = count > 1
            && b.try_map_bit(f.tile_start_and_end_present_flag, |v| {
                if !v && !first {
                    return Err(Av2CodecError::invalid("tile_start_and_end_present_flag", v));
                }
                Ok(v)
            })?;
        let (tg_start, tg_end) = if tile_start_and_end_present_flag {
            let width = grid.index_bits();
            let start = b.try_map_bits(f.tg_start, width, |v| {
                if (v == 0) != first || v >= u64::from(count) {
                    return Err(Av2CodecError::invalid("tg_start", v));
                }
                Ok(v as u16)
            })?;
            let end = b.try_map_bits(f.tg_end, width, |v| {
                if v < u64::from(start) || v >= u64::from(count) {
                    return Err(Av2CodecError::invalid("tg_end", v));
                }
                Ok(v as u16)
            })?;
            (start, end)
        } else {
            (0, count - 1)
        };
        let mut bru_tile_active = Vec::new();
        if bru {
            let needed = usize::from(tg_end - tg_start + 1);
            if count > 1 && !b.has_bits(needed) {
                return Err(
                    WireCodecError::eof_bits(needed, b.available_bits_up_to(needed)).into(),
                );
            }
            bru_tile_active.reserve_exact(needed);
            for i in tg_start..=tg_end {
                bru_tile_active.push(
                    count == 1
                        || b.scope_indexed(f.tile, u32::from(i), |b| b.bit(f.bru_tile_active))?,
                );
            }
        }
        let mut index = 0;
        while !b.is_byte_aligned() {
            b.scope_indexed(f.alignment, index, |b| {
                b.try_map_bit(f.zero_bit, |v| {
                    if v {
                        return Err(Av2CodecError::invalid("zero_bit", v));
                    }
                    Ok(())
                })
            })?;
            index += 1;
        }
        Ok(Self {
            continuation_prefix: prefix,
            tile_start_and_end_present_flag,
            tg_start,
            tg_end,
            bru_tile_active,
            tiles: Vec::new(),
        })
    }

    pub(super) fn payload<C: ByteCursor>(
        &mut self,
        c: &mut C,
        total: usize,
        info: &Av2TileInfo,
    ) -> Av2CodecResult<()> {
        let width = info.tile_size_bytes_minus_1.map(|n| n + 1);
        let count = usize::from(self.tg_end - self.tg_start + 1);
        // Reserve no more records than can possibly fit. The first short
        // length or payload is still read through the cursor for diagnostics.
        self.tiles.reserve_exact(count.min(c.remaining()));
        for i in self.tg_start..=self.tg_end {
            let len = if i == self.tg_end { None } else { width };
            self.tiles
                .push(c.scope_indexed(Self::F.tiles, u32::from(i), |c| {
                    let inactive =
                        self.bru_tile_active.get(usize::from(i - self.tg_start)) == Some(&false);
                    Av2Tile::parse(c, total, len, inactive)
                })?);
        }
        Ok(())
    }

    pub(crate) fn continuation(&self) -> Option<Av2Continuation> {
        Some(Av2Continuation {
            prefix: self.continuation_prefix?,
            tile_start_and_end_present_flag: self.tile_start_and_end_present_flag,
            tg_start: self.tg_start,
            tg_end: self.tg_end,
        })
    }

    pub(super) fn retained_heap_bytes(&self) -> usize {
        self.bru_tile_active.capacity() + self.tiles.capacity() * size_of::<Av2Tile>()
    }
}
