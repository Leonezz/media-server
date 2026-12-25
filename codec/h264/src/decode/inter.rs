//! Motion syntax, neighbouring predictors, reference selection and sample
//! prediction for P and B macroblocks (§§7.3.5, 8.4).

mod compensate;
mod motion;
mod partition;

use wire_codec::BitCursor;

use super::{
    Cell, DecodeError::Invalid, Macroblock, Method, Mode, Motion, Pixels, Rect, Result, Rows, Unit,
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
    fn cell(&self, mb: &Macroblock, ready: u16, x: isize, y: isize) -> Option<(Cell, Rows)> {
        // Table 6-4 works on sample coordinates. In particular, the D
        // fallback at yP-1 can belong to the opposite field from yP-4.
        if (0..16).contains(&x) && (0..16).contains(&y) {
            let index = y as usize / 4 * 4 + x as usize / 4;
            return (ready & (1 << index) != 0).then_some((mb.cells[index], mb.rows()));
        }
        let (other, px, py) = self.at.locate(x, y, 16, 16)?;
        let index = py / 4 * 4 + px / 4;
        let mut cell = other.cells[index];
        // §§8.4.1.3.2, 9.3.3.1.1.6–7. Neighbour motion lives in
        // the neighbour's coding grid. Normalise it before prediction
        // and before deriving ref_idx and mvd contexts.
        if other.field_coded != mb.field_coded {
            for m in cell.motion.iter_mut().flatten() {
                if mb.field_coded {
                    m.index *= 2;
                    m.vector[1] /= 2;
                    if let Some(delta) = &mut m.difference {
                        delta[1] /= 2;
                    }
                } else {
                    m.index /= 2;
                    m.vector[1] = m.vector[1].wrapping_mul(2);
                    if let Some(delta) = &mut m.difference {
                        // The context only distinguishes magnitudes through 32.
                        delta[1] = delta[1].saturating_mul(2);
                    }
                }
            }
        }
        Some((cell, other.rows()))
    }

    fn adjacent(&self, mb: &Macroblock, p: Part) -> [Option<Cell>; 2] {
        let x = 4 * p.x as isize;
        let y = 4 * p.y as isize;
        [
            self.cell(mb, u16::MAX, x - 1, y).map(|v| v.0),
            self.cell(mb, u16::MAX, x, y - 1).map(|v| v.0),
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
            if self.refs.field().is_some() {
                for (list, motion) in unit.motion.iter_mut().enumerate() {
                    if let Some(m) = motion {
                        m.field_target = self.refs.target_field(list, usize::from(m.index));
                    }
                }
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
