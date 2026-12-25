//! Tables 7-13, 7-14, 7-17 and 7-18. One ref_idx is coded per
//! macroblock partition, one mvd per sub-partition, in list-major order.

use wire_codec::BitCursor;

use super::{Inter, Part};
use crate::{
    decode::{DecodeError::Invalid, Macroblock, Mode, Motion, Result, entropy::Entropy},
    slice::SliceType,
};

#[derive(Default)]
pub(super) struct Parts {
    items: [Part; 16],
    length: usize,
}

impl Parts {
    pub fn iter(&self) -> impl Iterator<Item = Part> + '_ {
        self.items[..self.length].iter().copied()
    }

    fn push(&mut self, p: Part) {
        self.items[self.length] = p;
        self.length += 1;
    }

    fn sub(&mut self, index: usize, mask: u8, shape: usize) {
        let (width, height) = [(2, 2), (2, 1), (1, 2), (1, 1)][shape];
        for sub in 0..4 / (width * height) {
            let x = 2 * (index % 2) + (sub * width) % 2;
            let y = 2 * (index / 2) + (sub * width / 2) * height;
            self.push(Part {
                x,
                y,
                width,
                height,
                mask,
                index,
                sub: Some(sub),
            });
        }
    }

    fn macro_partitions(&mut self, b: bool, code: u8) -> Result<()> {
        let (masks, vertical) = match (b, code) {
            (false, 0) => {
                self.push(Part::whole(1));
                return Ok(());
            }
            (false, 1 | 2) => ([1, 1], code == 2),
            (true, 1..=3) => {
                self.push(Part::whole(code));
                return Ok(());
            }
            (true, 4..=21) => {
                const LISTS: [[u8; 2]; 9] = [
                    [1, 1],
                    [2, 2],
                    [1, 2],
                    [2, 1],
                    [1, 3],
                    [2, 3],
                    [3, 1],
                    [3, 2],
                    [3, 3],
                ];
                (LISTS[usize::from((code - 4) / 2)], code % 2 == 1)
            }
            _ => return Err(Invalid("inter macroblock type")),
        };
        let (width, height) = if vertical { (2, 4) } else { (4, 2) };
        for (index, mask) in masks.into_iter().enumerate() {
            self.push(Part {
                x: (width * index) % 4,
                y: (height * index) % 4,
                width,
                height,
                mask,
                index,
                sub: None,
            });
        }
        Ok(())
    }

    pub fn read(
        inter: &Inter<'_>,
        c: &mut impl BitCursor,
        entropy: &mut Entropy,
        mb: &mut Macroblock,
    ) -> Result<Self> {
        let mut parts = Self::default();
        let b = inter.header.slice_type == SliceType::B;
        let direct_shape = if inter.direct_8x8 { 0 } else { 3 };
        let skip = mb.mode == Mode::Skip;
        if !b && skip {
            parts.push(Part::whole(1));
        } else if skip || mb.mode == Mode::Direct {
            for i in 0..4 {
                parts.sub(i, 0, direct_shape);
            }
        } else {
            let code = mb.mb_type.ok_or(Invalid("missing inter macroblock type"))?;
            if matches!((b, code), (false, 3 | 4) | (true, 22)) {
                let mut sub = [0; 4];
                for (i, v) in sub.iter_mut().enumerate() {
                    *v = entropy.sub_type(c, i as u32, b)?;
                    let (mask, shape) = match (b, *v) {
                        (false, kind) => (1, usize::from(kind)),
                        (true, 0) => (0, direct_shape),
                        (true, kind @ 1..=3) => (kind, 0),
                        (true, kind @ 4..=9) => (1 + (kind - 4) / 2, 1 + usize::from(kind % 2)),
                        (true, kind) => (kind - 9, 3),
                    };
                    parts.sub(i, mask, shape);
                }
                mb.sub_mb_type = Some(sub);
            } else {
                parts.macro_partitions(b, code)?;
            }
        }

        if !skip {
            let lists = if b { 2 } else { 1 };
            for list in 0..lists {
                let active = inter.header.active_refs[list]
                    << u8::from(mb.field_coded && mb.field_picture.is_none());
                for mut part in parts
                    .iter()
                    .filter(|p| p.uses(list) && p.sub.unwrap_or(0) == 0)
                {
                    if part.sub.is_some() {
                        part.width = 2;
                        part.height = 2;
                    }
                    let index_coded = active > 1 && !(!b && mb.mb_type == Some(4));
                    let index = if index_coded {
                        let [a, b] = inter.adjacent(mb, part);
                        let nonzero = |n: Option<super::Cell>| {
                            usize::from(n.is_some_and(|n| {
                                !n.direct && n.motion[list].is_some_and(|m| m.index > 0)
                            }))
                        };
                        entropy.ref_idx(
                            c,
                            list,
                            part.index as u32,
                            active,
                            nonzero(a) + 2 * nonzero(b),
                        )?
                    } else {
                        0
                    };
                    for pos in part.cells() {
                        mb.cells[pos].motion[list] = Some(Motion {
                            index,
                            field_target: None,
                            index_coded,
                            vector: [0; 2],
                            difference: None,
                        });
                    }
                }
            }

            for list in 0..lists {
                for part in parts.iter().filter(|p| p.uses(list)) {
                    let neighbours = inter.adjacent(mb, part);
                    let sums = std::array::from_fn(|axis| {
                        neighbours
                            .iter()
                            .flatten()
                            .filter_map(|n| n.motion[list]?.difference)
                            .map(|delta| u32::from(delta[axis].unsigned_abs()))
                            .sum()
                    });
                    let slot = if let Some(i) = part.sub {
                        4 * part.index + i
                    } else {
                        part.index
                    };
                    let difference = entropy.mvd(c, list, slot as u32, sums)?;
                    for pos in part.cells() {
                        let mv = mb.cells[pos].motion[list]
                            .as_mut()
                            .ok_or(Invalid("missing motion reference"))?;
                        mv.difference = Some(difference);
                    }
                }
            }
        }
        Ok(parts)
    }
}
