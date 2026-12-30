//! AV2 v1.0.0 §7.21.7. All coordinates are relative to the visible output.
//! Only the two (one for 4:2:0 chroma) horizontally blended rows needed by
//! the next stripe are retained. Reference samples are never modified.

mod gaussian;

use super::{Av2ChromaFormat, DecodeError, MAX_LUMA_SAMPLES, Picture, Subsampling};
use crate::film_grain::{Av2FilmGrainBlockSize, Av2FilmGrainModel};

// §7.21.7.3 indexes the two axes independently by their subsampling.
const TEMPLATE_WIDTH: [usize; 2] = [82, 44];
const TEMPLATE_HEIGHT: [usize; 2] = [73, 38];
const AR_BORDER: usize = 3;

// §4.8 Round2, including negative products (not Round2Signed).
fn round(value: i32, shift: u8) -> i32 {
    (value + ((1 << shift) >> 1)) >> shift
}

struct Register(u16);

impl Register {
    fn draw(&mut self, bits: u8) -> usize {
        let r = self.0;
        let bit = (r ^ (r >> 1) ^ (r >> 3) ^ (r >> 12)) & 1;
        self.0 = (r >> 1) | (bit << 15);
        usize::from(self.0 >> (16 - bits))
    }

    fn stripe(seed: u16, luma_y: usize) -> Self {
        // The specification steps y in half-luma units, then takes y >> 3.
        let n = luma_y >> 4;
        let hi = (n * 37 + 178) & 255;
        let lo = (n * 173 + 105) & 255;
        Self(seed ^ ((hi << 8) | lo) as u16)
    }

    fn offset(&mut self, block: Av2FilmGrainBlockSize, sub: usize) -> usize {
        let value = (self.draw(9) * (3 - usize::from(block.as_u8()))) >> 6;
        for _ in 0..3 {
            self.draw(1);
        }
        if sub == 0 { 9 + 2 * value } else { 6 + value }
    }
}

#[derive(Clone, Copy)]
enum Component {
    Y,
    Cb,
    Cr,
}

struct Template {
    samples: Vec<i32>,
    stride: usize,
}

impl Template {
    fn chroma_predictor(&self, x: usize, y: usize, sub: Subsampling) -> i32 {
        // The luma footprint is anchored after the three-sample border.
        let x = AR_BORDER + ((x - AR_BORDER) << sub.x);
        let y = AR_BORDER + ((y - AR_BORDER) << sub.y);
        let mut sum = 0;
        for i in 0..=sub.y {
            for j in 0..=sub.x {
                sum += self.samples[(y + i) * self.stride + x + j];
            }
        }
        round(sum, (sub.x + sub.y) as u8)
    }
}

struct Scaling([i32; 256]);

impl Scaling {
    fn new(mut points: impl Iterator<Item = (u8, u8)>) -> Self {
        let mut table = [0; 256];
        let Some((mut x, mut y)) = points.next() else {
            return Self(table);
        };
        table[..usize::from(x)].fill(i32::from(y));
        for (end, next) in points {
            let dx = i32::from(end - x);
            let slope = (i32::from(next) - i32::from(y)) * ((65536 + (dx >> 1)) / dx);
            for i in x..end {
                table[usize::from(i)] = i32::from(y) + round(i32::from(i - x) * slope, 16);
            }
            (x, y) = (end, next);
        }
        table[usize::from(x)..].fill(i32::from(y));
        Self(table)
    }

    fn at(&self, sample: i32, shift: u8) -> i32 {
        let x = (sample >> shift) as usize;
        let start = self.0[x];
        if shift == 0 || x == 255 {
            return start;
        }
        let rem = sample & ((1 << shift) - 1);
        start + round((self.0[x + 1] - start) * rem, shift)
    }
}

struct Synthesis<'a> {
    model: &'a Av2FilmGrainModel,
    seed: u16,
    depth: u8,
    width: usize,
    chroma: Subsampling,
}

impl Synthesis<'_> {
    fn clip_grain(&self, value: i32) -> i32 {
        let half = 1 << (self.depth - 1);
        value.clamp(-half, half - 1)
    }

    // §7.21.7.3. Only called for active planes. All taps, including the
    // optional final luma predictor, were bounded and signed by the parser.
    fn generate(&self, component: Component, luma: Option<&Template>) -> Template {
        let m = self.model;
        let (mask, taps) = match component {
            Component::Y => (0, &m.ar_coeffs_y),
            Component::Cb => (0xb524, &m.ar_coeffs_cb),
            Component::Cr => (0x49d8, &m.ar_coeffs_cr),
        };
        let sub = self.subsampling(component);
        let (stride, rows) = (TEMPLATE_WIDTH[sub.x], TEMPLATE_HEIGHT[sub.y]);
        let mut register = Register(self.seed ^ mask);
        let mut samples = vec![0; stride * rows];
        for sample in &mut samples {
            let g = gaussian::GAUSSIAN[register.draw(11)];
            *sample = round(i32::from(g), 12 - self.depth + m.grain_scale_shift);
        }
        let lag = usize::from(m.ar_coeff_lag);
        for y in AR_BORDER..rows {
            for x in AR_BORDER..stride - AR_BORDER {
                let pos = y * stride + x;
                let mut sum = 0;
                let mut tap = 0;
                for row in y - lag..=y {
                    let start = row * stride + x - lag;
                    let end = (row * stride + x + lag + 1).min(pos);
                    for &neighbor in &samples[start..end] {
                        sum += neighbor * i32::from(taps[tap]);
                        tap += 1;
                    }
                }
                if let Some(luma) = luma {
                    sum += luma.chroma_predictor(x, y, sub) * i32::from(taps[tap]);
                }
                samples[pos] =
                    self.clip_grain(samples[pos] + round(sum, m.ar_coeff_shift_minus_6 + 6));
            }
        }
        Template { samples, stride }
    }

    fn subsampling(&self, component: Component) -> Subsampling {
        match component {
            Component::Y => Subsampling { x: 0, y: 0 },
            Component::Cb | Component::Cr => self.chroma,
        }
    }

    fn overlap(&self, old: i32, new: i32, edge: usize, sub: usize) -> i32 {
        let (a, b) = match (sub, edge) {
            (1, _) => (23, 22),
            (_, 0) => (27, 17),
            _ => (17, 27),
        };
        self.clip_grain(round(a * old + b * new, 5))
    }

    // §7.21.7.5. Walk the same block offsets on every plane. The right
    // overlap is fetched from the previous block's template; the bottom
    // overlap is saved only after horizontal blending, before vertical blending.
    fn add<T: Copy + Into<i32> + TryFrom<i32>>(
        &self,
        component: Component,
        samples: &mut [T],
        template: &Template,
        scale: &Scaling,
        luma: Option<&[T]>,
    ) -> Result<(), DecodeError> {
        let m = self.model;
        let sub = self.subsampling(component);
        let width = self.width.div_ceil(1 << sub.x);
        let height = samples.len() / width;
        let block = match m.film_grain_block_size {
            Av2FilmGrainBlockSize::Block16 => 16,
            Av2FilmGrainBlockSize::Block32 => 32,
        };
        let (block_w, block_h) = (block >> sub.x, block >> sub.y);
        let edge = if m.overlap_flag { 2 } else { 0 };
        let (left_edge, top_edge) = (edge >> sub.x, edge >> sub.y);
        let mut tail = vec![0; width * top_edge];
        let shift = self.depth - 8;
        let max = (1 << self.depth) - 1;
        let (low, high) = if m.clip_to_restricted_range {
            let limit = if matches!(component, Component::Y) || m.fg_mc_identity {
                235
            } else {
                240
            };
            (16 << shift, limit << shift)
        } else {
            (0, max)
        };
        let mix = match component {
            Component::Y => None,
            Component::Cb => m.cb_mult.zip(m.cb_luma_mult).zip(m.cb_offset),
            Component::Cr => m.cr_mult.zip(m.cr_luma_mult).zip(m.cr_offset),
        };
        for y in (0..height).step_by(block_h) {
            let mut register = Register::stripe(self.seed, y << sub.y);
            let mut previous = 0;
            for x in (0..width).step_by(block_w) {
                let oy = register.offset(m.film_grain_block_size, sub.y);
                let ox = register.offset(m.film_grain_block_size, sub.x);
                let origin = oy * template.stride + ox;
                for i in 0..(block_h + top_edge).min(height - y) {
                    let row = i * template.stride;
                    for j in 0..block_w.min(width - x) {
                        let mut g = template.samples[origin + row + j];
                        if x > 0 && j < left_edge {
                            let left = template.samples[previous + row + block_w + j];
                            g = self.overlap(left, g, j, sub.x);
                        }
                        let col = x + j;
                        if i >= block_h {
                            tail[(i - block_h) * width + col] = g;
                            continue;
                        }
                        if y > 0 && i < top_edge {
                            g = self.overlap(tail[i * width + col], g, i, sub.y);
                        }
                        let dst = &mut samples[(y + i) * width + col];
                        let orig = (*dst).into();
                        let index = if let Some(luma) = luma {
                            // §7.21.7.5 averages horizontally only. At an
                            // odd visible right edge replicate the last pixel.
                            let start = ((y + i) << sub.y) * self.width;
                            let x = col << sub.x;
                            let a = luma[start + x].into();
                            let avg = if sub.x == 0 {
                                a
                            } else {
                                let b = luma[start + (x + 1).min(self.width - 1)].into();
                                round(a + b, 1)
                            };
                            if let Some(((mult, luma_mult), offset)) = mix {
                                let sum = avg * (i32::from(luma_mult) - 128)
                                    + orig * (i32::from(mult) - 128);
                                ((sum >> 6) + ((i32::from(offset) - 256) << shift)).clamp(0, max)
                            } else {
                                avg
                            }
                        } else {
                            orig
                        };
                        let noise = round(scale.at(index, shift) * g, 8 + m.grain_scaling_minus_8);
                        *dst = T::try_from((orig + noise).clamp(low, high))
                            .map_err(|_| DecodeError::InconsistentPicture)?;
                    }
                }
                previous = origin;
            }
        }
        Ok(())
    }
}

// §7.21.2 supplies visible rows, already cropped with ceiling division for
// subsampled planes. Copy exactly those samples into the final display storage.
pub(super) fn synthesize<'a, T, I>(
    picture: &Picture,
    model: &Av2FilmGrainModel,
    seed: u16,
    rows: impl Fn(usize) -> I,
) -> Result<[Vec<T>; 3], DecodeError>
where
    T: Copy + Into<i32> + TryFrom<i32> + 'a,
    I: Iterator<Item = &'a [T]>,
{
    let (w, h) = picture.size();
    let mut planes = [Vec::new(), Vec::new(), Vec::new()];
    let mono = picture.chroma_format() == Av2ChromaFormat::Monochrome;
    for (c, plane) in planes.iter_mut().take(if mono { 1 } else { 3 }).enumerate() {
        let (width, height) = Subsampling::plane(picture.chroma_format(), c).size((w, h));
        let len = width
            .checked_mul(height)
            .filter(|&n| n <= MAX_LUMA_SAMPLES)
            .ok_or(DecodeError::Limit)? as usize;
        plane
            .try_reserve_exact(len)
            .map_err(|_| DecodeError::Limit)?;
        for row in rows(c).take(height as usize) {
            if row.len() != width as usize {
                return Err(DecodeError::InconsistentPicture);
            }
            plane.extend_from_slice(row);
        }
        if plane.len() != len {
            return Err(DecodeError::InconsistentPicture);
        }
    }

    let synthesis = Synthesis {
        model,
        seed,
        depth: picture.bit_depth(),
        width: w as usize,
        chroma: Subsampling::plane(picture.chroma_format(), 1),
    };
    let luma = model
        .y_curve
        .as_ref()
        .map(|_| synthesis.generate(Component::Y, None));
    let scale = Scaling::new(
        model
            .y_curve
            .iter()
            .flat_map(|c| c.points.iter())
            .map(|p| (p.value, p.scaling)),
    );
    let [y, cb, cr] = &mut planes;
    // Chroma scaling uses the ungrained luma from the same visible picture.
    if !mono {
        for (component, samples, independent) in [
            (
                Component::Cb,
                cb,
                model
                    .cb_curve
                    .as_ref()
                    .map(|c| Scaling::new(c.points.iter().map(|p| (p.value, p.scaling)))),
            ),
            (
                Component::Cr,
                cr,
                model
                    .cr_curve
                    .as_ref()
                    .map(|c| Scaling::new(c.points.iter().map(|p| (p.value, p.scaling)))),
            ),
        ] {
            if let Some(lut) = independent
                .as_ref()
                .or(model.chroma_scaling_from_luma.then_some(&scale))
            {
                let pattern = synthesis.generate(component, luma.as_ref());
                synthesis.add(component, samples, &pattern, lut, Some(y))?;
            }
        }
    }
    if let Some(pattern) = luma {
        synthesis.add(Component::Y, y, &pattern, &scale, None)?;
    }
    Ok(planes)
}
