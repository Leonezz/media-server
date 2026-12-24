//! Motion syntax, neighbouring predictors, reference selection and sample
//! prediction for progressive P and B macroblocks (§§7.3.5, 8.4).

mod compensate;
mod motion;
mod partition;

use wire_codec::BitCursor;

use super::{
    Cell, DecodeError::Invalid, Macroblock, Method, Mode, Motion, Pixels, Rect, Result, Unit,
    entropy::Entropy, neighbours::Location, probe::Probe, reference::Store,
};
use crate::{picture::SliceReferences, slice::SliceHeader};

pub(super) struct Inter<'a> {
    pub at: Location<'a>,
    pub address: usize,
    pub header: &'a SliceHeader,
    pub refs: &'a SliceReferences,
    pub store: &'a Store,
    pub poc: i64,
    pub direct_8x8: bool,
    pub weighted_bipred_idc: u8,
}

/// Coordinates and dimensions in 4×4 luma cells relative to this macroblock.
/// Mask bit 0 selects L0, bit 1 selects L1. Direct is derived separately.
#[derive(Clone, Copy, Default)]
struct Part {
    x: usize,
    y: usize,
    width: usize,
    height: usize,
    mask: u8,
    index: usize,
    sub: Option<usize>,
}

impl Part {
    fn whole(mask: u8) -> Self {
        Self {
            width: 4,
            height: 4,
            mask,
            ..Default::default()
        }
    }
    fn uses(self, list: usize) -> bool {
        self.mask & (1 << list) != 0
    }
    fn cells(self) -> impl Iterator<Item = usize> {
        (self.y..self.y + self.height)
            .flat_map(move |y| (self.x..self.x + self.width).map(move |x| 4 * y + x))
    }
    fn rect(self, at: Location<'_>) -> Rect {
        Rect {
            x: (at.x + 4 * self.x) as u32,
            y: (at.y + 4 * self.y) as u32,
            width: (4 * self.width) as u32,
            height: (4 * self.height) as u32,
        }
    }
}

impl Inter<'_> {
    fn cell(&self, mb: &Macroblock, ready: u16, x: isize, y: isize) -> Option<Cell> {
        let index = y.rem_euclid(4) as usize * 4 + x.rem_euclid(4) as usize;
        if (0..4).contains(&x) && (0..4).contains(&y) {
            return (ready & (1 << index) != 0).then_some(mb.cells[index]);
        }
        Some(self.at.external(x, y, 4, 4)?.cells[index])
    }

    fn adjacent(&self, mb: &Macroblock, p: Part) -> [Option<Cell>; 2] {
        let x = p.x as isize;
        let y = p.y as isize;
        [
            self.cell(mb, u16::MAX, x - 1, y),
            self.cell(mb, u16::MAX, x, y - 1),
        ]
    }

    /// Return noSubMbPartSizeLessThan8x8Flag for transform-size signalling.
    pub fn predict(
        &self,
        c: &mut impl BitCursor,
        entropy: &mut Entropy,
        mb: &mut Macroblock,
        pixels: &mut Pixels,
        mut probe: Option<&mut Probe>,
    ) -> Result<bool> {
        let parts = partition::Parts::read(self, c, entropy, mb)?;
        let mut ready = 0;
        let mut large = true;
        for part in parts.iter() {
            large &= part.width >= 2 && part.height >= 2;
            let mut unit = Unit::new(part.rect(self.at), part.index as u8, Method::Inter);
            unit.sub_index = part.sub.map(|x| x as u8);
            if part.mask == 0 {
                self.direct(mb, part, &mut unit)?;
            } else if mb.mode == Mode::Skip {
                self.skip(mb, &mut unit);
            } else {
                self.explicit(mb, ready, part, &mut unit)?;
            }
            let selected = probe.as_deref_mut().filter(|p| unit.rect.contains(p.point));
            self.compensate(pixels, &mut unit, selected)?;
            for cell in part.cells() {
                mb.cells[cell] = Cell {
                    direct: part.mask == 0,
                    motion: unit.motion,
                };
                ready |= 1 << cell;
            }
            if let Some(p) = &mut probe
                && unit.rect.contains(p.point)
            {
                p.unit = Some(unit);
            }
        }
        if ready != u16::MAX {
            return Err(Invalid("incomplete macroblock partitions"));
        }
        Ok(large)
    }
}
