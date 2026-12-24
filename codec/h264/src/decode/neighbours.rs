//! H.264 §6.4. Neighbours used by prediction and entropy coding cannot
//! cross a slice boundary, even when both slices are in the same picture.
//! Deblocking has a separate availability rule and uses the full map.

use super::{Geometry, Macroblock};

// Inverse luma4x4BlkIdx scan. Each four consecutive blocks form one 8×8.
pub(super) const RASTER: [usize; 16] = [0, 1, 4, 5, 2, 3, 6, 7, 8, 9, 12, 13, 10, 11, 14, 15];

#[derive(Clone, Copy)]
pub(super) struct Location<'a> {
    pub x: usize,
    pub y: usize,
    pub left: Option<&'a Macroblock>,
    pub top: Option<&'a Macroblock>,
    pub corner: Option<&'a Macroblock>,
    pub next: Option<&'a Macroblock>,
}

impl<'a> Location<'a> {
    pub fn new(geometry: Geometry, blocks: &'a [Macroblock], slice: u32, addr: usize) -> Self {
        let [x, y] = geometry.origin(addr);
        let width = geometry.stride();
        let get = |address| {
            blocks
                .get(address)
                .filter(|mb: &&Macroblock| mb.slice_index == slice)
        };
        Self {
            x,
            y,
            left: if x > 0 { get(addr - 1) } else { None },
            top: if y > 0 { get(addr - width) } else { None },
            corner: if x > 0 && y > 0 {
                get(addr - width - 1)
            } else {
                None
            },
            next: if y > 0 && x + 16 < geometry.width as usize {
                get(addr - width + 1)
            } else {
                None
            },
        }
    }

    pub fn external(
        self,
        x: isize,
        y: isize,
        width: isize,
        height: isize,
    ) -> Option<&'a Macroblock> {
        match (x < 0, y < 0, x >= width) {
            (true, true, _) => self.corner,
            (false, true, true) => self.next,
            (false, true, false) => self.top,
            (true, false, _) if y < height => self.left,
            _ => None,
        }
    }

    pub fn count(self, predicate: impl Fn(&Macroblock) -> bool) -> usize {
        usize::from(self.left.is_some_and(&predicate))
            + usize::from(self.top.is_some_and(predicate))
    }
}
