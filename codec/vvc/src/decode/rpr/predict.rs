//! H.266 V4 §8.5.6.3.1–4. Compute the integer
//! coordinates and phase of each tap relative to the subblock origin.
//! Rounding the scaled origin per sample would lose the specified step.
use super::filters::*;
use super::{DecodeError, Result, backend};
use crate::{access::VvcReferenceScale, decode::Rect};
use oxideav_h266::{
    affine::{
        AffineLumaFilterSet, DiffMvArray, apply_prof_to_subblock,
        predict_luma_subblock_affine_high_precision,
    },
    gpm::{GpmContext, blend_gpm_into_plane_hp, derive_gpm_partition},
    inter::{
        BCW_W_LUT, ExplicitWpTables, MotionVector, blend_bi_hp_into, explicit_weighted_sample_pred,
    },
    reconstruct::{PictureBuffer, PicturePlane},
};

const UNITY: i64 = 1 << 14;
const FILTER_1_5: u32 = 20_480;
const FILTER_2: u32 = 28_672;

pub(super) struct Reference<'a> {
    pub prof: Option<&'a DiffMvArray>,
    pub index: i32,
    pub source: &'a PictureBuffer,
    pub prediction: Prediction,
}

impl Reference<'_> {
    fn plane(&self, rect: Rect, component: u32, depth: u32) -> Result<Vec<i32>> {
        let src = match component {
            0 => &self.source.luma,
            1 => &self.source.cb,
            _ => &self.source.cr,
        };
        if src.bit_depth != depth || src.width == 0 || src.height == 0 {
            return Err(DecodeError::InconsistentPicture);
        }
        if let Some(diff) = self.prof {
            if component != 0
                || self.prediction.filter != LumaFilter::Affine
                || self.prediction.scale.constraints_active
            {
                return Err(DecodeError::InconsistentPicture);
            }
            // §§8.5.6.3–4. Fetch the integer halo before refinement,
            // keeping signed precision for §8.5.6.6.
            let block = predict_luma_subblock_affine_high_precision(
                rect.x,
                rect.y,
                rect.width,
                rect.height,
                src,
                self.prediction.motion,
                AffineLumaFilterSet::Set0,
            )
            .map_err(backend)?;
            return apply_prof_to_subblock(&block, diff, depth).map_err(backend);
        }
        Ok(self.prediction.plane(src, rect, component != 0))
    }
}

// §§8.5.7.1–2. Interpolate both complete CU rectangles. Blend the
// signed predictions once, before LMCS and the coded residual.
pub(super) fn write_geometric(
    parts: &[Reference<'_>; 2],
    partition: u32,
    rect: Rect,
    component: u32,
    dst: &mut PicturePlane,
) -> Result<()> {
    let [sx, sy] = if component == 0 {
        [1; 2]
    } else {
        parts[0].prediction.subsampling
    };
    let (w, h) = (rect.width / sx, rect.height / sy);
    let (angle, distance) = derive_gpm_partition(partition);
    let depth = dst.bit_depth;
    let context = GpmContext::new(w, h, angle, distance, component, depth, sx, sy);
    let a = parts[0].plane(rect, component, depth)?;
    let b = parts[1].plane(rect, component, depth)?;
    blend_gpm_into_plane_hp(
        dst,
        rect.x / sx,
        rect.y / sy,
        w,
        h,
        &a,
        &b,
        &context,
        component,
        depth,
    );
    Ok(())
}

// §8.5.6.6. The two references can have different windows, step sizes
// and interpolation phases. Preserve signed precision until their blend.
pub(super) fn write(
    lists: &[Option<Reference<'_>>; 2],
    bcw: u8,
    rect: Rect,
    component: u32,
    weights: Option<&ExplicitWpTables>,
    dst: &mut PicturePlane,
) -> Result<()> {
    let chroma = component != 0;
    let predict = |input: &Reference<'_>| input.plane(rect, component, dst.bit_depth);
    let first = lists
        .iter()
        .flatten()
        .next()
        .ok_or(DecodeError::InconsistentPicture)?;
    let [sx, sy] = if chroma {
        first.prediction.subsampling
    } else {
        [1; 2]
    };
    let (x, y, w, h) = (rect.x / sx, rect.y / sy, rect.width / sx, rect.height / sy);
    let l0 = lists[0].as_ref().map(predict).transpose()?;
    let l1 = lists[1].as_ref().map(predict).transpose()?;
    // §8.5.6.6.1 selects explicit weighting only when bcwIdx == 0.
    // Scaling already excluded DMVR. Retain the list identity even when
    // only L1 was selected, including for chroma offsets and denominators.
    let samples = if bcw == 0
        && let Some(table) = weights
    {
        let params = |list: usize| {
            // §7.4.8 requires a weight entry for every active slot,
            // even when the flags in that entry infer default weights.
            // Only an unused direction may omit its parameters.
            let index = match &lists[list] {
                None => -1,
                Some(r) if table.entry(list, r.index).is_some() => r.index,
                Some(_) => return Err(DecodeError::InconsistentPicture),
            };
            Ok(table.params(list, index, component, dst.bit_depth))
        };
        let denom = if chroma {
            table.chroma_log2_denom
        } else {
            table.luma_log2_denom
        };
        explicit_weighted_sample_pred(
            w as usize,
            h as usize,
            l0.as_deref(),
            l1.as_deref(),
            l0.is_some(),
            l1.is_some(),
            denom,
            params(0)?,
            params(1)?,
            dst.bit_depth,
        )
        .map_err(backend)?
    } else if let (Some(a), Some(b)) = (&l0, &l1) {
        if usize::from(bcw) >= BCW_W_LUT.len() {
            return Err(DecodeError::InconsistentPicture);
        }
        blend_bi_hp_into(dst, x, y, w, h, a, b, bcw, dst.bit_depth);
        return Ok(());
    } else {
        // (978)–(979) have the same rounding for either list.
        let mut uni = l0.or(l1).ok_or(DecodeError::InconsistentPicture)?;
        for p in &mut uni {
            *p = uni_sample(*p, dst.bit_depth);
        }
        uni
    };
    for (i, row) in samples.chunks_exact(w as usize).enumerate() {
        let start = (y as usize + i) * dst.stride + x as usize;
        for (sample, &p) in dst.samples[start..].iter_mut().zip(row) {
            *sample = p as u16;
        }
    }
    Ok(())
}

#[inline]
pub(in crate::decode) fn uni_precision(depth: u32) -> u32 {
    14u32.saturating_sub(depth).max(2)
}

#[inline]
pub(in crate::decode) fn uni_sample(value: i32, depth: u32) -> i32 {
    let shift = uni_precision(depth);
    ((value + (1 << (shift - 1))) >> shift).clamp(0, (1 << depth) - 1)
}

pub(in crate::decode) fn luma_filter(phase: usize, alternative: bool) -> &'static [i16; 8] {
    if alternative && phase == 8 {
        &HALF_PEL
    } else {
        &LUMA_NORMAL[phase]
    }
}

pub(in crate::decode) fn chroma_filter(phase: usize) -> &'static [i16; 4] {
    &CHROMA_NORMAL[phase]
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LumaFilter {
    Normal,
    HalfPel,
    Affine,
}

pub(super) struct Prediction {
    pub current: [i64; 2],
    pub reference: [i64; 2],
    pub scale: VvcReferenceScale,
    pub collocated: [bool; 2],
    pub subsampling: [u32; 2],
    pub motion: MotionVector,
    pub filter: LumaFilter,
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
            alternative: self.filter == LumaFilter::HalfPel && q == UNITY,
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
        } else if self.filter == LumaFilter::Affine {
            filter(
                src,
                x.taps(w, src.width, Axis::affine),
                y.taps(h, src.height, Axis::affine),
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

struct Taps<const N: usize, C: 'static> {
    indices: [usize; N],
    coefficients: &'static [C; N],
}

impl Axis {
    fn taps<const N: usize, C: 'static>(
        &self,
        length: u32,
        limit: usize,
        coefficients: fn(&Self, usize) -> &'static [C; N],
    ) -> Vec<Taps<N, C>> {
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
        } else {
            luma_filter(phase, self.alternative)
        }
    }

    // Tables 30–32. Zero padding in the subblock merge list has
    // MotionModelIdc == 1 even with affine prediction disabled.
    fn affine(&self, phase: usize) -> &'static [i32; 8] {
        let set = if self.scale > FILTER_2 {
            AffineLumaFilterSet::Set2
        } else if self.scale > FILTER_1_5 {
            AffineLumaFilterSet::Set1
        } else {
            AffineLumaFilterSet::Set0
        };
        &set.table()[phase]
    }

    fn chroma(&self, phase: usize) -> &'static [i16; 4] {
        if self.scale > FILTER_2 {
            &CHROMA_2[phase]
        } else if self.scale > FILTER_1_5 {
            &CHROMA_1_5[phase]
        } else {
            chroma_filter(phase)
        }
    }
}

// (932)–(936) and (950)–(954). An identity phase computes the
// same shift as the one-dimensional path even when the depth exceeds 12.
fn filter<const N: usize, C: Copy>(
    src: &PicturePlane,
    cols: Vec<Taps<N, C>>,
    rows: Vec<Taps<N, C>>,
) -> Vec<i32>
where
    i64: From<C>,
{
    let mut samples = Vec::with_capacity(rows.len() * cols.len());
    let shift = (src.bit_depth - 8).min(4);
    for y in rows {
        for x in &cols {
            samples.push(separable(x.coefficients, y.coefficients, shift, |k, j| {
                src.samples[y.indices[j] * src.stride + x.indices[k]]
            }));
        }
    }
    samples
}

#[inline]
pub(in crate::decode) fn separable<const N: usize, C: Copy>(
    x: &[C; N],
    y: &[C; N],
    shift: u32,
    mut sample: impl FnMut(usize, usize) -> u16,
) -> i32
where
    i64: From<C>,
{
    let mut sum = 0i64;
    for (j, &c) in y.iter().enumerate() {
        if i64::from(c) == 0 {
            continue;
        }
        let mut horizontal = 0i64;
        for (k, &b) in x.iter().enumerate() {
            let value: i64 = sample(k, j).into();
            horizontal += i64::from(b) * value;
        }
        sum += (horizontal >> shift) * i64::from(c);
    }
    (sum >> 6) as i32
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxideav_h266::inter::WpRefEntry;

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
            filter: LumaFilter::HalfPel,
        }
    }

    #[test]
    fn affine_padding_uses_tables_30_to_32_per_axis() {
        for (scale, expected) in [
            (20_480, [0, 3, -11, 40, 40, -11, 3, 0]),
            (20_481, [0, -3, 2, 33, 33, 2, -3, 0]),
            (28_672, [0, -3, 2, 33, 33, 2, -3, 0]),
            (28_673, [0, -6, 11, 27, 27, 11, -6, 0]),
        ] {
            let p = prediction(scale, 16_384);
            assert_eq!(*p.axis(0, 0, false).affine(8), expected);
            assert_eq!(
                *p.axis(1, 0, false).affine(8),
                [0, 3, -11, 40, 40, -11, 3, 0]
            );
        }

        // At x = 4 a 2/3 ratio selects phase 11. An impulse in the
        // last tap distinguishes affine padding from an 8×8 SbCol.
        let mut source = PicturePlane::filled(12, 4, 0);
        source.samples[6] = 128;
        let rect = Rect {
            x: 4,
            y: 0,
            width: 4,
            height: 4,
        };
        let mut p = prediction(10_923, 16_384);
        p.filter = LumaFilter::Normal;
        assert_eq!(p.plane(&source, rect, false)[0], -128);
        p.filter = LumaFilter::Affine;
        assert_eq!(p.plane(&source, rect, false)[0], 0);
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
        first.filter = LumaFilter::Normal;
        first.motion.x = 8;
        // Table 27 phase 8, tap 2. A clipped first list would give 64
        // instead of 42 when combined with the constant second list.
        assert_eq!(first.plane(&a.luma, rect, false)[0], -11 * 255);
        let refs = [
            Some(Reference {
                prof: None,
                index: 0,
                source: &a,
                prediction: first,
            }),
            Some(Reference {
                prof: None,
                index: 0,
                source: &b,
                prediction: prediction(16_384, 16_384),
            }),
        ];
        let mut dst = PicturePlane::filled(12, 4, 0);
        write(&refs, 0, rect, 0, None, &mut dst).unwrap();
        assert_eq!(dst.samples[3], 42);
        write(&refs, 3, rect, 0, None, &mut dst).unwrap();
        assert_eq!(dst.samples[3], 171);
        let weights = ExplicitWpTables {
            l1: vec![WpRefEntry {
                luma_flag: true,
                luma_weight: -1,
                ..Default::default()
            }],
            ..Default::default()
        };
        // A nonzero BCW index takes priority over explicit weighting.
        write(&refs, 3, rect, 0, Some(&weights), &mut dst).unwrap();
        assert_eq!(dst.samples[3], 171);
        let before = dst.samples.clone();
        // Explicit weighting would require the missing L0 slot.
        assert!(matches!(
            write(&refs, 0, rect, 0, Some(&weights), &mut dst),
            Err(DecodeError::InconsistentPicture)
        ));
        assert!(write(&refs, BCW_W_LUT.len() as u8, rect, 0, None, &mut dst).is_err());
        assert!(write(&[None, None], 0, rect, 0, None, &mut dst).is_err());
        assert_eq!(dst.samples, before);
    }

    #[test]
    fn list_one_uses_its_own_weight_index_and_component_offsets() {
        let source = PictureBuffer::yuv420_filled_bd(8, 8, 128, 10);
        let mut lists = [
            None,
            Some(Reference {
                prof: None,
                index: 1,
                source: &source,
                prediction: prediction(16_384, 16_384),
            }),
        ];
        let table = ExplicitWpTables {
            luma_log2_denom: 2,
            chroma_log2_denom: 1,
            l0: vec![],
            l1: vec![
                WpRefEntry::default(),
                WpRefEntry {
                    luma_flag: true,
                    chroma_flag: true,
                    luma_weight: 3,
                    luma_offset: -7,
                    chroma_weight: [1, 3],
                    chroma_offset: [17, -23],
                },
            ],
        };
        let rect = Rect {
            x: 0,
            y: 0,
            width: 8,
            height: 8,
        };
        // 128*3/4 - 7*4, 512*1/2 + 17*4 and 512*3/2 - 23*4.
        for (component, extent, expected) in [(0, 8, 68), (1, 4, 324), (2, 4, 676)] {
            let mut dst = PicturePlane::filled_bd(extent, extent, 0, 10);
            write(&lists, 0, rect, component, Some(&table), &mut dst).unwrap();
            assert!(dst.samples.iter().all(|&p| p == expected));
        }
        // A missing active entry must never select inferred weights.
        lists[1].as_mut().unwrap().index = 2;
        let mut dst = PicturePlane::filled_bd(8, 8, 0, 10);
        assert!(matches!(
            write(&lists, 0, rect, 0, Some(&table), &mut dst),
            Err(DecodeError::InconsistentPicture)
        ));
        assert!(dst.samples.iter().all(|&p| p == 0));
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
