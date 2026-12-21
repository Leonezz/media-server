//! Fractional-sample interpolation and weighted prediction (§8.5.3.3).
//! Keep signed intermediate values at 14-bit precision up to the final
//! combination of lists; clip only at the component output.

use super::{
    Frame, Image, Motion, Rect, Result,
    trace::{Inputs, Sample, Tap},
};
use crate::slice::Weight;

const LUMA: [[i16; 8]; 4] = [
    [0, 0, 0, 64, 0, 0, 0, 0],
    [-1, 4, -10, 58, 17, -5, 1, 0],
    [-1, 4, -11, 40, 40, -11, 4, -1],
    [0, 1, -5, 17, 58, -10, 4, -1],
];
const CHROMA: [[i16; 4]; 8] = [
    [0, 64, 0, 0],
    [-2, 58, 10, -2],
    [-4, 54, 16, -2],
    [-6, 46, 28, -4],
    [-4, 36, 36, -4],
    [-4, 28, 46, -6],
    [-2, 16, 54, -4],
    [-2, 10, 58, -2],
];

struct Source<'a> {
    image: &'a Image,
    frame: u32,
    motion: Motion,
    phase: [u8; 2],
    origin: [i32; 2],
    weights: [&'static [i16]; 2],
    plane: usize,
    width: usize,
    height: usize,
}

impl<'a> Source<'a> {
    fn new(image: &'a Image, frame: u32, motion: Motion, plane: usize) -> Self {
        let shift = if plane == 0 { 2 } else { 3 };
        let phase = motion.mv.map(|v| (v & ((1 << shift) - 1)) as u8);
        let origin = motion.mv.map(|v| i32::from(v) >> shift);
        let weights = phase.map(|p| -> &'static [i16] {
            if p == 0 {
                &[64]
            } else if plane == 0 {
                &LUMA[usize::from(p)]
            } else {
                &CHROMA[usize::from(p)]
            }
        });
        Self {
            image,
            frame,
            motion,
            phase,
            origin,
            weights,
            plane,
            width: image.stride(plane),
            height: image.height >> usize::from(plane != 0),
        }
    }

    fn sample(&self, x: usize, y: usize, mut taps: Option<&mut Vec<Tap>>) -> i32 {
        let source = &self.image.planes[self.plane];
        let ax = x as i32 + self.origin[0];
        let ay = y as i32 + self.origin[1];
        if self.phase == [0; 2] && taps.is_none() {
            let xx = ax.clamp(0, self.width as i32 - 1) as usize;
            let yy = ay.clamp(0, self.height as i32 - 1) as usize;
            return i32::from(source[yy * self.width + xx]) << (14 - self.image.bit_depth);
        }
        let [horizontal, vertical] = self.weights;
        let left = ax - (horizontal.len() as i32 - 1) / 2;
        let top = ay - (vertical.len() as i32 - 1) / 2;
        let mut sum = 0;
        for (j, &v) in vertical.iter().enumerate() {
            if v == 0 {
                continue;
            }
            let ry = top + j as i32;
            let yy = ry.clamp(0, self.height as i32 - 1) as usize;
            let mut row = 0;
            for (i, &h) in horizontal.iter().enumerate() {
                if h == 0 {
                    continue;
                }
                let rx = left + i as i32;
                let xx = rx.clamp(0, self.width as i32 - 1) as usize;
                let value = source[yy * self.width + xx];
                row += i32::from(h) * i32::from(value);
                if let Some(records) = taps.as_mut() {
                    records.push(Tap {
                        sample: Sample {
                            at: (xx, yy),
                            value,
                        },
                        requested: (rx, ry),
                        weights: [h, v],
                    });
                }
            }
            sum += (row >> (self.image.bit_depth - 8)) * i32::from(v);
        }
        sum >> 6
    }
}

impl Frame<'_, '_> {
    pub(super) fn compensate(
        &mut self,
        rect: Rect,
        motion: [Option<Motion>; 2],
        weights: Option<[Option<[Weight; 3]>; 2]>,
    ) -> Result<()> {
        let references = |list: usize| -> Result<_> {
            let Some(m) = motion[list] else {
                return Ok(None);
            };
            let (reference, _) = self.reference(self.segment, list, usize::from(m.index))?;
            Ok(Some((reference, m)))
        };
        let refs = [references(0)?, references(1)?];
        let max = self.image.max();
        let precision = 14 - self.image.bit_depth;
        for plane in 0..3 {
            let area = rect.component(plane);
            let sources = refs.map(|item| item.map(|(r, m)| Source::new(&r.image, r.id, m, plane)));
            let stride = self.image.stride(plane);
            let mut shift = precision;
            let mut factors = [1; 2];
            let mut offsets = 0;
            if let Some(table) = weights {
                for (list, entry) in table.iter().enumerate() {
                    if let Some(w) = entry {
                        shift = precision + w[plane].log2_denom;
                        factors[list] = i32::from(w[plane].weight);
                        offsets += w[plane].offset;
                    }
                }
            }
            let bi = refs.iter().all(Option::is_some);
            let bias = if bi {
                (offsets + 1) << shift
            } else {
                (offsets << shift) + (1 << (shift - 1))
            };
            shift += u8::from(bi);
            let selected = self.watch.as_ref().map(|w| w.component(plane));
            let mut taps = Vec::new();
            for y in area.y..area.y + area.height {
                for x in area.x..area.x + area.width {
                    let observe = selected == Some((x, y));
                    let mut value = bias;
                    for (list, src) in sources.iter().enumerate() {
                        let Some(src) = src else {
                            continue;
                        };
                        let interpolated = src.sample(x, y, observe.then_some(&mut taps));
                        value += factors[list] * interpolated;
                        if observe && let Some(w) = &mut self.watch {
                            w.observer.inputs(
                                plane,
                                Inputs::Inter {
                                    list,
                                    motion: src.motion,
                                    frame: src.frame,
                                    image: src.image,
                                    phase: src.phase,
                                    interpolated,
                                    fractional_bits: precision,
                                    taps: &taps,
                                },
                            );
                            taps.clear();
                        }
                    }
                    self.image.planes[plane][y * stride + x] =
                        (value >> shift).clamp(0, max) as u16;
                }
            }
        }
        Ok(())
    }
}
