//! Fractional-sample interpolation and weighted prediction (§8.5.3.3).
//! Keep signed intermediates until the final list combination. Even at
//! depths above 12, interpolation retains at least two fractional bits.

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

/// §8.5.3.3.2–4. Each filter has six coefficient bits. The first
/// pass discards at most four of those bits, the second discards six.
fn fractional_bits(depth: u8) -> u8 {
    14 - depth.min(12)
}

struct Source {
    frame: u32,
    motion: Motion,
    phase: [u8; 2],
    origin: [i32; 2],
    weights: [&'static [i16]; 2],
    plane: usize,
    width: usize,
    height: usize,
}

impl Source {
    fn new(image: &Image, frame: u32, motion: Motion, plane: usize) -> Self {
        let grid = image.grid(plane);
        // Vectors are in quarter luma samples. Chroma interpolation uses
        // eighth-sample phases even on axes without subsampling.
        let [dx, dy] = motion.mv.map(i32::from);
        let (shift, mv) = if plane == 0 {
            (2, [dx, dy])
        } else {
            (3, [dx << (1 - grid.x), dy << (1 - grid.y)])
        };
        let phase = mv.map(|v| (v & ((1 << shift) - 1)) as u8);
        let origin = mv.map(|v| v >> shift);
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
            frame,
            motion,
            phase,
            origin,
            weights,
            plane,
            width: image.stride(plane),
            height: image.height >> grid.y,
        }
    }

    fn sample(&self, image: &Image, x: usize, y: usize, mut taps: Option<&mut Vec<Tap>>) -> i32 {
        let source = &image.planes[self.plane];
        let ax = x as i32 + self.origin[0];
        let ay = y as i32 + self.origin[1];
        if self.phase == [0; 2] && taps.is_none() {
            let xx = ax.clamp(0, self.width as i32 - 1) as usize;
            let yy = ay.clamp(0, self.height as i32 - 1) as usize;
            return i32::from(source[yy * self.width + xx]) << fractional_bits(image.bit_depth);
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
            sum += (row >> (6 - fractional_bits(image.bit_depth))) * i32::from(v);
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
            let reference = self.reference(self.segment, list, usize::from(m.index))?;
            Ok(Some((reference, m)))
        };
        let refs = [references(0)?, references(1)?];
        let max = self.image.max();
        let precision = fractional_bits(self.image.bit_depth);
        for plane in 0..self.image.component_count() {
            let grid = self.image.grid(plane);
            let area = grid.component(rect);
            let sources = refs.map(|item| {
                item.map(|(r, m)| (r, Source::new(r.image(&self.image), r.id(), m, plane)))
            });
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
            let selected = self.watch.as_ref().map(|w| grid.point(w.point));
            let mut taps = Vec::new();
            for y in area.y..area.y + area.height {
                for x in area.x..area.x + area.width {
                    let observe = selected == Some((x, y));
                    let mut value = bias;
                    for (list, src) in sources.iter().enumerate() {
                        let Some((reference, src)) = src else {
                            continue;
                        };
                        // A current-picture reference borrows only for this read.
                        // Availability and non-overlap were checked per partition.
                        let image = reference.image(&self.image);
                        let interpolated = src.sample(image, x, y, observe.then_some(&mut taps));
                        value += factors[list] * interpolated;
                        if observe && let Some(w) = &mut self.watch {
                            w.observer.inputs(
                                plane,
                                Inputs::Inter {
                                    list,
                                    motion: src.motion,
                                    frame: src.frame,
                                    before_filter: matches!(
                                        reference,
                                        super::PredictionRef::Current { .. }
                                    ),
                                    image,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_fractional_phase_preserves_the_signed_native_precision_and_source_reads() {
        for bit_depth in 8..=16 {
            let mut image = Image {
                width: 16,
                height: 16,
                crop: Rect::square(0, 0, 16),
                bit_depth,
                chroma_format: crate::params::HevcChromaFormatIdc::Chroma420,
                video_signal: None,
                planes: std::array::from_fn(|c| {
                    let len = if c == 0 { 256 } else { 64 };
                    (0..len)
                        .map(|i| ((i * 289 + i * i * 13 + 75 * c) % (1 << bit_depth)) as u16)
                        .collect()
                }),
            };
            for c in 0..3 {
                let steps = if c == 0 { 4 } else { 8 };
                let stride = image.stride(c);
                let dim = stride as i32;
                for fy in 0..steps {
                    for fx in 0..steps {
                        let motion = Motion {
                            index: 0,
                            mv: [fx - steps, fy - steps],
                        };
                        let src = Source::new(&image, 1, motion, c);
                        assert_eq!(src.phase, [fx as u8, fy as u8]);
                        for coordinate in [0, stride / 2, stride - 1] {
                            let mut taps = Vec::new();
                            let value = src.sample(&image, coordinate, coordinate, Some(&mut taps));
                            assert_eq!(src.sample(&image, coordinate, coordinate, None), value);
                            // Independently reconstruct the two rounding stages from
                            // the reported input coordinates and signed coefficients.
                            let mut acc = 0i64;
                            let mut weight = 0;
                            for row in taps.chunk_by(|a, b| a.requested.1 == b.requested.1) {
                                let mut sum = 0i64;
                                for tap in row {
                                    let (x, y) = tap.requested;
                                    let x = x.clamp(0, dim - 1) as usize;
                                    let y = y.clamp(0, dim - 1) as usize;
                                    assert_eq!(tap.sample.at, (x, y));
                                    let px = image.planes[c][y * stride + x];
                                    assert_eq!(tap.sample.value, px);
                                    let [h, v] = tap.weights.map(i64::from);
                                    assert_eq!(v, i64::from(row[0].weights[1]));
                                    weight += h * v;
                                    sum += h * i64::from(px);
                                }
                                acc += sum.div_euclid(1 << (bit_depth - 8).min(4))
                                    * i64::from(row[0].weights[1]);
                            }
                            assert_eq!(weight, 64 * 64);
                            assert_eq!(i64::from(value), acc.div_euclid(64));
                            if fx == 0 && fy == 0 {
                                assert_eq!(taps.len(), 1);
                                assert_eq!(
                                    value,
                                    i32::from(taps[0].sample.value) << (14 - bit_depth.min(12))
                                );
                            }
                        }
                    }
                }
            }
            // Half-pel luma coefficient at +2 is −11/64. Clipping here
            // would corrupt weighted and bidirectional predictions.
            image.planes[0].fill(0);
            image.planes[0][4 * 16 + 6] = 1 << (bit_depth - 2);
            let motion = Motion {
                index: 0,
                mv: [2, 0],
            };
            let src = Source::new(&image, 1, motion, 0);
            assert_eq!(
                src.sample(&image, 4, 4, None),
                -704 << bit_depth.saturating_sub(12)
            );
        }
    }
}
