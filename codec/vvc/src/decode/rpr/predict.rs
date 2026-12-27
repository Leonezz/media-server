//! H.266 V4 §8.5.6.3.1–4, translational motion. Compute the integer
//! coordinates and phase of each tap relative to the subblock origin.
//! Rounding the scaled origin per sample would lose the specified step.
use super::filters::*;
use super::{DecodeError, Result};
use crate::{access::VvcReferenceScale, decode::Rect};
use oxideav_h266::{
    inter::{BCW_W_LUT, MotionVector, blend_bi_hp_into},
    reconstruct::{PictureBuffer, PicturePlane},
};

const UNITY: i64 = 1 << 14;
const FILTER_1_5: u32 = 20_480;
const FILTER_2: u32 = 28_672;

pub(super) struct Reference<'a> {
    pub source: &'a PictureBuffer,
    pub prediction: Prediction,
}

// §8.5.6.6.2. The two references can have different windows, step sizes
// and interpolation phases. Preserve signed precision until their blend.
pub(super) fn write(
    lists: &[Option<Reference<'_>>; 2],
    bcw: u8,
    rect: Rect,
    component: u32,
    dst: &mut PicturePlane,
) -> Result<()> {
    let chroma = component != 0;
    let predict = |input: &Reference<'_>| {
        let frame = input.source;
        let src = match component {
            0 => &frame.luma,
            1 => &frame.cb,
            _ => &frame.cr,
        };
        if src.bit_depth != dst.bit_depth || src.width == 0 || src.height == 0 {
            return Err(DecodeError::InconsistentPicture);
        }
        Ok(input.prediction.plane(src, rect, chroma))
    };
    let mut active = lists.iter().flatten();
    let first = active.next().ok_or(DecodeError::InconsistentPicture)?;
    let [sx, sy] = if chroma {
        first.prediction.subsampling
    } else {
        [1; 2]
    };
    let (x, y, w, h) = (rect.x / sx, rect.y / sy, rect.width / sx, rect.height / sy);
    let a = predict(first)?;
    if let Some(second) = active.next() {
        if usize::from(bcw) >= BCW_W_LUT.len() {
            return Err(DecodeError::InconsistentPicture);
        }
        let b = predict(second)?;
        blend_bi_hp_into(dst, x, y, w, h, &a, &b, bcw, dst.bit_depth);
    } else {
        // (978)–(979) have the same rounding for either list.
        let shift = 14u32.saturating_sub(dst.bit_depth).max(2);
        let max = (1 << dst.bit_depth) - 1;
        for (i, row) in a.chunks_exact(w as usize).enumerate() {
            let start = (y as usize + i) * dst.stride + x as usize;
            for (sample, &p) in dst.samples[start..].iter_mut().zip(row) {
                *sample = ((p + (1 << (shift - 1))) >> shift).clamp(0, max) as u16;
            }
        }
    }
    Ok(())
}

pub(super) struct Prediction {
    pub current: [i64; 2],
    pub reference: [i64; 2],
    pub scale: VvcReferenceScale,
    pub collocated: [bool; 2],
    pub subsampling: [u32; 2],
    pub motion: MotionVector,
    pub half_pel: bool,
}

struct Axis {
    start: i64,
    step: i64,
    fraction: u32,
    scale: u32,
    alternative: bool,
}

impl Prediction {
    fn axis(&self, axis: usize, anchor: u32, chroma: bool) -> Axis {
        let ratio = [self.scale.x, self.scale.y][axis];
        let q = i64::from(ratio);
        let fraction = if chroma { 5 } else { 4 };
        let unit = if chroma {
            i64::from(self.subsampling[axis])
        } else {
            1
        };
        let mv = i64::from([self.motion.x, self.motion.y][axis]);
        // §8.5.2.13, (904)–(921). Inferred collocation is true when
        // the chroma samples on this axis are not subsampled.
        let mv = if chroma { mv * 2 / unit } else { mv };
        let add = if chroma && !self.collocated[axis] {
            8 * (q - UNITY)
        } else {
            0
        };
        let pos = (i64::from(anchor) - self.current[axis]) / unit;
        let scaled = ((pos << fraction) + mv) * q + add;
        let rounded = scaled.signum() * ((scaled.abs() + (1 << (fraction + 3))) >> (fraction + 4));
        Axis {
            start: rounded + ((self.reference[axis] / unit) << 10),
            step: (q + 8) >> 4,
            fraction,
            scale: ratio,
            alternative: self.half_pel && q == UNITY,
        }
    }

    pub(super) fn plane(&self, src: &PicturePlane, rect: Rect, chroma: bool) -> Vec<i32> {
        let x = self.axis(0, rect.x, chroma);
        let y = self.axis(1, rect.y, chroma);
        let [sw, sh] = if chroma { self.subsampling } else { [1; 2] };
        let (w, h) = (rect.width / sw, rect.height / sh);
        if chroma {
            filter(
                src,
                x.taps(w, src.width, Axis::chroma),
                y.taps(h, src.height, Axis::chroma),
            )
        } else {
            filter(
                src,
                x.taps(w, src.width, Axis::luma),
                y.taps(h, src.height, Axis::luma),
            )
        }
    }
}

struct Taps<const N: usize> {
    indices: [usize; N],
    coefficients: &'static [i16; N],
}

impl Axis {
    fn taps<const N: usize>(
        &self,
        length: u32,
        limit: usize,
        coefficients: fn(&Self, usize) -> &'static [i16; N],
    ) -> Vec<Taps<N>> {
        let shift = 10 - self.fraction;
        (0..length)
            .map(|i| {
                let pos = (self.start + i64::from(i) * self.step + (1 << (shift - 1))) >> shift;
                let integer = pos >> self.fraction;
                let phase = (pos & ((1 << self.fraction) - 1)) as usize;
                let begin = integer + 1 - (N / 2) as i64;
                Taps {
                    indices: std::array::from_fn(|j| {
                        (begin + j as i64).clamp(0, limit as i64 - 1) as usize
                    }),
                    coefficients: coefficients(self, phase),
                }
            })
            .collect()
    }

    fn luma(&self, phase: usize) -> &'static [i16; 8] {
        if self.scale > FILTER_2 {
            &LUMA_2[phase]
        } else if self.scale > FILTER_1_5 {
            &LUMA_1_5[phase]
        } else if self.alternative && phase == 8 {
            &HALF_PEL
        } else {
            &LUMA_NORMAL[phase]
        }
    }

    fn chroma(&self, phase: usize) -> &'static [i16; 4] {
        if self.scale > FILTER_2 {
            &CHROMA_2[phase]
        } else if self.scale > FILTER_1_5 {
            &CHROMA_1_5[phase]
        } else {
            &CHROMA_NORMAL[phase]
        }
    }
}

// (932)–(936) and (950)–(954). An identity phase computes the
// same shift as the one-dimensional path even when the depth exceeds 12.
fn filter<const N: usize>(src: &PicturePlane, cols: Vec<Taps<N>>, rows: Vec<Taps<N>>) -> Vec<i32> {
    let mut samples = Vec::with_capacity(rows.len() * cols.len());
    let shift = (src.bit_depth - 8).min(4);
    for y in rows {
        for x in &cols {
            let mut sum = 0i64;
            for (j, &c) in y.coefficients.iter().enumerate() {
                if c == 0 {
                    continue;
                }
                let start = y.indices[j] * src.stride;
                let mut horizontal = 0i64;
                for (k, &b) in x.coefficients.iter().enumerate() {
                    horizontal += i64::from(b) * i64::from(src.samples[start + x.indices[k]]);
                }
                sum += (horizontal >> shift) * i64::from(c);
            }
            samples.push((sum >> 6) as i32);
        }
    }
    samples
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prediction(x: u32, y: u32) -> Prediction {
        Prediction {
            current: [0; 2],
            reference: [0; 2],
            scale: VvcReferenceScale {
                x,
                y,
                constraints_active: true,
                translation: None,
            },
            collocated: [true, false],
            subsampling: [2, 2],
            motion: MotionVector::ZERO,
            half_pel: true,
        }
    }

    #[test]
    fn ratios_select_independent_filters_at_the_exact_thresholds() {
        for (scale, luma, chroma) in [
            (16_384, &HALF_PEL, &CHROMA_NORMAL),
            (20_480, &LUMA_NORMAL[8], &CHROMA_NORMAL),
            (20_481, &LUMA_1_5[8], &CHROMA_1_5),
            (28_672, &LUMA_1_5[8], &CHROMA_1_5),
            (28_673, &LUMA_2[8], &CHROMA_2),
        ] {
            let pred = prediction(scale, 16_384);
            assert_eq!(pred.axis(0, 0, false).luma(8), luma);
            assert_eq!(pred.axis(1, 0, false).luma(8), &HALF_PEL);
            assert_eq!(pred.axis(0, 0, true).chroma(17), &chroma[17]);
        }
        for row in LUMA_NORMAL
            .into_iter()
            .chain(LUMA_1_5)
            .chain(LUMA_2)
            .chain([HALF_PEL])
        {
            assert_eq!(row.into_iter().sum::<i16>(), 64);
        }
        for row in CHROMA_NORMAL.into_iter().chain(CHROMA_1_5).chain(CHROMA_2) {
            assert_eq!(row.into_iter().sum::<i16>(), 64);
        }
    }

    #[test]
    fn signed_filter_outputs_are_blended_before_rounding_and_clipping() {
        let mut a = PictureBuffer::yuv420_filled(12, 4, 0);
        a.luma.samples[2] = 255;
        let b = PictureBuffer::yuv420_filled(12, 4, 128);
        let rect = Rect {
            x: 3,
            y: 0,
            width: 4,
            height: 4,
        };
        let mut first = prediction(16_384, 16_384);
        first.half_pel = false;
        first.motion.x = 8;
        // Table 27 phase 8, tap 2. A clipped first list would give 64
        // instead of 42 when combined with the constant second list.
        assert_eq!(first.plane(&a.luma, rect, false)[0], -11 * 255);
        let refs = [
            Some(Reference {
                source: &a,
                prediction: first,
            }),
            Some(Reference {
                source: &b,
                prediction: prediction(16_384, 16_384),
            }),
        ];
        let mut dst = PicturePlane::filled(12, 4, 0);
        write(&refs, 0, rect, 0, &mut dst).unwrap();
        assert_eq!(dst.samples[3], 42);
        write(&refs, 3, rect, 0, &mut dst).unwrap();
        assert_eq!(dst.samples[3], 171);
        let before = dst.samples.clone();
        assert!(write(&refs, BCW_W_LUT.len() as u8, rect, 0, &mut dst).is_err());
        assert!(write(&[None, None], 0, rect, 0, &mut dst).is_err());
        assert_eq!(dst.samples, before);
    }

    #[test]
    fn clip_every_tap_after_chroma_phase_correction() {
        let rect = Rect {
            x: 0,
            y: 0,
            width: 8,
            height: 8,
        };
        let mut pred = prediction(32_768, 8_192);
        // (912)-(917), vertical half-sample collocation only.
        assert_eq!(pred.axis(0, 0, true).start, 0);
        assert_eq!(pred.axis(1, 0, true).start, -128);
        pred.motion = MotionVector { x: -17, y: 13 };
        for depth in [8, 10, 12, 16] {
            let max = ((1u32 << depth) - 1) as u16;
            let mut src = PicturePlane::filled_bd(2, 2, 0, depth);
            src.samples.copy_from_slice(&[1, 2, max - 1, max]);
            for (origin, expected) in [
                ([-32, -32], 1),
                ([32, -32], 2),
                ([-32, 32], max - 1),
                ([32, 32], max),
            ] {
                pred.reference = origin;
                for units in [[2, 2], [2, 1], [1, 1]] {
                    pred.subsampling = units;
                    for chroma in [false, true] {
                        let pixels = pred.plane(&src, rect, chroma);
                        let n = if chroma {
                            64 / (units[0] * units[1])
                        } else {
                            64
                        };
                        let shift = 14u32.saturating_sub(depth).max(2);
                        assert_eq!(pixels, vec![i32::from(expected) << shift; n as usize]);
                    }
                }
            }
        }
    }
}
