//! H.264 §6.4. Prediction and entropy contexts cannot cross a slice
//! boundary. Deblocking uses the same sample map with its own availability.

use super::{Geometry, Macroblock, Rows};

// Inverse luma4x4BlkIdx scan. Each four consecutive blocks form one 8×8.
pub(super) const RASTER: [usize; 16] = [0, 1, 4, 5, 2, 3, 6, 7, 8, 9, 12, 13, 10, 11, 14, 15];

/// Top members of the left and upper macroblock pairs. Both the skip
/// inference and the CABAC pair flag use these two neighbours (§7.4.4).
pub(super) fn pair_modes(
    geometry: Geometry,
    blocks: &[Macroblock],
    slice: u32,
    index: usize,
) -> [Option<bool>; 2] {
    let width = geometry.stride();
    let top = index - (index / width % 2) * width;
    let left = (!top.is_multiple_of(width)).then(|| top - 1);
    [left, top.checked_sub(2 * width)].map(|slot| {
        slot.and_then(|i| blocks.get(i))
            .filter(|m| m.slice_index == slice)
            .map(|m| m.field_coded)
    })
}

#[derive(Clone, Copy)]
pub(super) struct Location<'a> {
    /// Position in the current frame or field, in luma samples.
    pub x: usize,
    pub y: usize,
    pub rows: Rows,
    pub left: Option<&'a Macroblock>,
    pub top: Option<&'a Macroblock>,
    slice: u32,
    stride: usize,
    blocks: &'a [Macroblock],
}

impl<'a> Location<'a> {
    pub fn new(
        geometry: Geometry,
        blocks: &'a [Macroblock],
        slice: u32,
        index: usize,
        field: bool,
    ) -> Self {
        let [x, y] = geometry.origin(index, field);
        let rows = Rows::new(field, index / geometry.stride());
        let mut at = Self {
            x,
            y,
            rows,
            left: None,
            top: None,
            slice,
            stride: geometry.stride(),
            blocks,
        };
        at.left = at.external(-1, 0, 16, 16);
        at.top = at.external(0, -1, 16, 16);
        at
    }

    // Table 6-4 expressed through physical coordinates. A frame neighbour
    // splits a pair in half, a field neighbour splits it by line parity.
    // This choice must be made for each sample, even within a single edge.
    pub fn locate(
        self,
        x: isize,
        y: isize,
        w: usize,
        h: usize,
    ) -> Option<(&'a Macroblock, usize, usize)> {
        if y >= h as isize || x >= w as isize && y >= 0 {
            return None;
        }
        let col = (self.x / 16 * w).checked_add_signed(x)?;
        if col / w >= self.stride {
            return None;
        }
        let line = self.rows.physical((self.y / 16 * h).checked_add_signed(y)?);
        let row = line / h;
        let top = (row & !1) * self.stride + col / w;
        let field = self.blocks.get(top)?.field_coded;
        let member = if field { line % 2 } else { row % 2 };
        let mb = self
            .blocks
            .get(top + member * self.stride)
            .filter(|m| m.slice_index == self.slice)?;
        let local = if field { line / 2 } else { line };
        Some((mb, col % w, local % h))
    }

    pub fn external(self, x: isize, y: isize, w: usize, h: usize) -> Option<&'a Macroblock> {
        self.locate(x, y, w, h).map(|(m, _, _)| m)
    }

    /// Neighbour of a transform or prediction block, in 4×4 units.
    pub fn block(self, x: isize, y: isize, w: usize, h: usize) -> Option<(&'a Macroblock, usize)> {
        // The immediately preceding sample is at -1, not -4.
        let (m, px, py) = self.locate((4 * x).max(-1), (4 * y).max(-1), w, h)?;
        Some((m, py / 4 * (w / 4) + px / 4))
    }

    /// Construct the two edge masks used by coded_block_pattern. The
    /// chroma context is a macroblock property at (-1,0). Each luma bit
    /// refers to the 8×8 containing the actual adjacent sample.
    pub fn patterns(self) -> [Option<u8>; 2] {
        let left = self.left.map(|m| {
            let mut bits = m.pattern & 0x30;
            for i in 0..2 {
                if let Some((edge, _, y)) = self.locate(-1, 8 * i, 16, 16) {
                    bits |= ((edge.pattern >> (2 * (y / 8) + 1)) & 1) << (2 * i + 1);
                }
            }
            bits
        });
        [left, self.top.map(|m| m.pattern)]
    }

    pub fn count(self, predicate: impl Fn(&Macroblock) -> bool) -> usize {
        usize::from(self.left.is_some_and(&predicate))
            + usize::from(self.top.is_some_and(predicate))
    }
}
