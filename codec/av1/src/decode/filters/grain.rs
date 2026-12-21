//! AV1 §7.18.3 display-only film grain. Offset selection is shared across
//! planes by restarting the same stripe seed. Only the previous stripe's
//! overlap rows are retained, independent of the picture height.

use super::{Frame, TileError, check_cancelled, clip, rounded, tables::GAUSSIAN};
use crate::{headers::FilmGrain, seq::Av1SequenceHeader};

struct Random(u16);

impl Random {
    fn next(&mut self, bits: u32) -> usize {
        let v = self.0;
        let feedback = (v ^ (v >> 1) ^ (v >> 3) ^ (v >> 12)) & 1;
        self.0 = (v >> 1) | (feedback << 15);
        usize::from(self.0 >> (16 - bits))
    }

    fn stripe(seed: u16, index: usize) -> Self {
        let high = ((index * 37 + 178) & 255) << 8;
        let low = (index * 173 + 105) & 255;
        Self(seed ^ (high | low) as u16)
    }
}

struct Texture {
    samples: Vec<i32>,
    stride: usize,
    bound: i32,
}

impl Texture {
    fn generate(grain: &FilmGrain, plane: usize, depth: u8, luma: Option<&Texture>) -> Self {
        let (stride, rows) = if plane == 0 { (82, 73) } else { (44, 38) };
        let bound = 1 << (depth - 1);
        let mut samples = vec![0; stride * rows];
        if !grain.points[plane].is_empty() || (plane > 0 && grain.chroma_scaling_from_luma) {
            let mut random = Random(grain.seed ^ [0, 0xb524, 0x49d8][plane]);
            let shift = 12 - depth + grain.grain_scale_shift;
            for sample in &mut samples {
                *sample = rounded(i32::from(GAUSSIAN[random.next(11)]), shift);
            }
            let lag = usize::from(grain.ar_coeff_lag);
            let weights = &grain.ar_coeffs[plane];
            for y in 3..rows {
                for x in 3..stride - 3 {
                    let mut sum = 0;
                    let mut k = 0;
                    // The causal neighborhood is lag complete rows above
                    // plus the lag samples immediately to the left.
                    for row in y - lag..=y {
                        let end = if row == y { x } else { x + lag + 1 };
                        for col in x - lag..end {
                            sum += samples[row * stride + col] * i32::from(weights[k]);
                            k += 1;
                        }
                    }
                    if let Some(y_texture) = luma
                        && !grain.points[0].is_empty()
                    {
                        let lx = 3 + 2 * (x - 3);
                        let ly = 3 + 2 * (y - 3);
                        let mut area = 0;
                        for dy in 0..2 {
                            for dx in 0..2 {
                                area += y_texture.at(lx + dx, ly + dy);
                            }
                        }
                        sum += rounded(area, 2) * i32::from(weights[k]);
                    }
                    let v = &mut samples[y * stride + x];
                    *v = (*v + rounded(sum, grain.ar_coeff_shift)).clamp(-bound, bound - 1);
                }
            }
        }
        Self {
            samples,
            stride,
            bound,
        }
    }

    fn at(&self, x: usize, y: usize) -> i32 {
        self.samples[y * self.stride + x]
    }

    fn overlap(&self, old: i32, new: i32, index: usize, chroma: bool) -> i32 {
        let (a, b) = if chroma {
            (23, 22)
        } else if index == 0 {
            (27, 17)
        } else {
            (17, 27)
        };
        rounded(old * a + new * b, 5).clamp(-self.bound, self.bound - 1)
    }
}

struct Scaling([i32; 256]);

impl Scaling {
    fn new(points: &[(u8, u8)]) -> Self {
        let mut table = [0; 256];
        if let Some(&(first, value)) = points.first() {
            table[..usize::from(first)].fill(i32::from(value));
        }
        for pair in points.windows(2) {
            let (x0, y0) = pair[0];
            let (x1, y1) = pair[1];
            let distance = i32::from(x1 - x0);
            let slope = (i32::from(y1) - i32::from(y0)) * ((65536 + distance / 2) / distance);
            for x in x0..x1 {
                table[usize::from(x)] = i32::from(y0) + rounded(slope * i32::from(x - x0), 16);
            }
        }
        if let Some(&(x, y)) = points.last() {
            table[usize::from(x)..].fill(i32::from(y));
        }
        Self(table)
    }

    fn at(&self, value: i32, shift: u8) -> i32 {
        let i = (value >> shift) as usize;
        let start = self.0[i];
        if shift == 0 || i == 255 {
            return start;
        }
        let fraction = value & ((1 << shift) - 1);
        start + rounded((self.0[i + 1] - start) * fraction, shift)
    }
}

struct Synthesis<'a> {
    grain: &'a FilmGrain,
    src: &'a Frame,
    identity: bool,
}

impl Synthesis<'_> {
    fn scale_input(&self, plane: usize, x: usize, y: usize, sample: i32) -> i32 {
        if plane == 0 {
            return sample;
        }
        let luma = &self.src.planes[0];
        let a = i32::from(luma.at(2 * x, 2 * y));
        let b = i32::from(luma.at((2 * x + 1).min(luma.width - 1), 2 * y));
        let avg = (a + b + 1) >> 1;
        if self.grain.chroma_scaling_from_luma {
            return avg;
        }
        let i = plane - 1;
        let merged = avg * (i32::from(self.grain.luma_mult[i]) - 128)
            + sample * (i32::from(self.grain.mult[i]) - 128);
        let offset = (i32::from(self.grain.offset[i]) - 256) << (self.src.bit_depth - 8);
        i32::from(clip((merged >> 6) + offset, self.src.bit_depth))
    }

    fn plane(
        &self,
        plane: usize,
        texture: &Texture,
        out: &mut Frame,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<(), TileError> {
        let grain = self.grain;
        let chroma = plane != 0;
        if grain.points[plane].is_empty() && (!chroma || !grain.chroma_scaling_from_luma) {
            return Ok(());
        }
        let shift = self.src.bit_depth - 8;
        let scale = Scaling::new(
            &grain.points[if grain.chroma_scaling_from_luma {
                0
            } else {
                plane
            }],
        );
        let (min, max) = if grain.clip_to_restricted_range {
            let top = if chroma && !self.identity { 240 } else { 235 };
            (16 << shift, top << shift)
        } else {
            (0, (256 << shift) - 1)
        };
        let dst = &mut out.planes[plane];
        let width = dst.width;
        let extent = if chroma { 16 } else { 32 };
        let overlap = extent / 16;
        let mut stripe = vec![0; width * (extent + overlap)];
        let mut tail = vec![0; width * overlap];
        for (index, y0) in (0..dst.height).step_by(extent).enumerate() {
            check_cancelled(cancelled)?;
            let mut random = Random::stripe(grain.seed, index);
            for x0 in (0..width).step_by(extent) {
                let pattern = random.next(8);
                let offset = |v| if chroma { 6 + v } else { 9 + 2 * v };
                let ox = offset(pattern >> 4);
                let oy = offset(pattern & 15);
                for (row, line) in stripe.chunks_exact_mut(width).enumerate() {
                    let end = width.min(x0 + extent + overlap);
                    for (col, dst) in line[x0..end].iter_mut().enumerate() {
                        let noise = texture.at(ox + col, oy + row);
                        *dst = if grain.overlap_flag && x0 > 0 && col < overlap {
                            texture.overlap(*dst, noise, col, chroma)
                        } else {
                            noise
                        };
                    }
                }
            }
            for row in 0..extent.min(dst.height - y0) {
                let y = y0 + row;
                for x in 0..width {
                    let index = row * width + x;
                    let mut noise = stripe[index];
                    if grain.overlap_flag && y0 > 0 && row < overlap {
                        noise = texture.overlap(tail[index], noise, row, chroma);
                    }
                    let sample = i32::from(self.src.planes[plane].at(x, y));
                    let value = self.scale_input(plane, x, y, sample);
                    let delta = rounded(noise * scale.at(value, shift), grain.grain_scaling);
                    dst.set(x, y, (sample + delta).clamp(min, max) as u16);
                }
            }
            if grain.overlap_flag {
                tail.copy_from_slice(&stripe[extent * width..]);
            }
        }
        Ok(())
    }
}

pub(super) fn run(
    sequence: &Av1SequenceHeader,
    grain: &FilmGrain,
    src: &Frame,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<Frame, TileError> {
    let mut out = src.clone();
    let synthesis = Synthesis {
        grain,
        src,
        identity: sequence.color_config.matrix_coefficients.as_u8() == 0,
    };
    let luma = Texture::generate(grain, 0, src.bit_depth, None);
    synthesis.plane(0, &luma, &mut out, cancelled)?;
    for plane in 1..src.planes.len() {
        check_cancelled(cancelled)?;
        let chroma = Texture::generate(grain, plane, src.bit_depth, Some(&luma));
        synthesis.plane(plane, &chroma, &mut out, cancelled)?;
    }
    Ok(out)
}
