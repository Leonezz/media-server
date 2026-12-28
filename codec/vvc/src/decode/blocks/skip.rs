//! H.266 V4 §§8.5.2.13, 8.5.6.3.2, 8.5.6.3.4 and 8.5.6.6.2, Tables 27, 33.
//! A verified skip CU has no residual. A single translational list excludes
//! DMVR, BDOF and PROF. The picture admission proof excludes in-loop filters.
use super::{BlockMap, CodingUnit, InterMotion, Mode, Translation, VvcReferenceSource};
use crate::{VvcChromaFormat, decode::rpr, output::VvcSliceReferences};
use oxideav_h266::inter::ExplicitWpTables;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Eligible {
    None,
    Luma,
    All,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkipPlane {
    Luma,
    /// Cb and Cr have the same motion and filter. Supply samples from
    /// the requested component only.
    Chroma,
}

#[derive(Clone, Copy, Debug)]
pub struct Skip {
    pub slice_index: usize,
    pub list: usize,
    pub motion: Translation,
    pub bit_depth: u8,
    /// Only luma has an alternative half-sample interpolation filter.
    pub hpel_if_idx: Option<u8>,
    motion_scale: [i32; 2],
    point: [u32; 2],
    size: [u32; 2],
}

#[derive(Clone, Copy, Debug)]
pub struct SkipTap {
    /// Requested component coordinates before picture-edge extension.
    pub requested: (i32, i32),
    pub at: (u32, u32),
    /// Horizontal and vertical Table 27 or 33 entries, including zero weights.
    pub weights: [i16; 2],
}

#[derive(Clone, Copy, Debug)]
pub struct SkipPrediction {
    /// Signed displacement in the requested component's sample grid.
    /// The original spatial MV remains in 1/16 luma units on [Skip].
    pub delta: [i32; 2],
    /// Motion and phase precision in the requested component's sample grid.
    pub denominator: u8,
    pub phase: [u8; 2],
    pub interpolated: i32,
    pub fractional_bits: u32,
    pub value: u16,
}

impl CodingUnit {
    fn skip_motion(&self) -> Option<(usize, Translation)> {
        if self.mode != Mode::Inter || !self.skip || !self.merge {
            return None;
        }
        let (list, motion) = match self.motion {
            InterMotion::Translational([Some(mv), None]) => (0, mv),
            InterMotion::Translational([None, Some(mv)]) => (1, mv),
            _ => return None,
        };
        matches!(motion.reference, VvcReferenceSource::Picture { .. }).then_some((list, motion))
    }

    pub(super) fn eligible_planes<R>(
        &self,
        references: &VvcSliceReferences<R>,
        weights: Option<&ExplicitWpTables>,
        single_tree: bool,
    ) -> Eligible {
        let Some((list, mv)) = self.skip_motion() else {
            return Eligible::None;
        };
        // §§7.4.9, 8.5.6.3 and 8.5.6.6.1. A shifted window can have
        // unit ratios. Check the effective scaling of the selected slot.
        if !references.lists[list]
            .get(usize::from(mv.ref_idx))
            .is_some_and(|r| r.active && r.scale.is_some_and(|s| !s.constraints_active))
        {
            return Eligible::None;
        }
        // The decoder uses explicit chroma composition if either weight
        // is signalled. Chroma-only weights still use the default Y path.
        if let Some(weights) = weights {
            let Some(entry) = weights.entry(list, i32::from(mv.ref_idx)) else {
                return Eligible::None;
            };
            if entry.luma_flag {
                return Eligible::None;
            }
            if entry.chroma_flag {
                return Eligible::Luma;
            }
        }
        if single_tree {
            Eligible::All
        } else {
            Eligible::Luma
        }
    }
}

impl BlockMap {
    /// Query coded component coordinates. Only a physical, single-list,
    /// unweighted same-resolution prediction with a proved path to the
    /// final component sample is eligible.
    pub fn skip_at(&self, plane: SkipPlane, x: u32, y: u32) -> Option<Skip> {
        let format = self.skip_format?;
        let (sw, sh) = match plane {
            SkipPlane::Luma => (1, 1),
            SkipPlane::Chroma if format.chroma == VvcChromaFormat::Monochrome => return None,
            SkipPlane::Chroma => format.chroma.units(),
        };
        let unit = self.at(x.checked_mul(sw)?, y.checked_mul(sh)?)?;
        let hpel = unit.hpel_if_idx.filter(|&index| index <= 1)?;
        // (606)–(607). Convert 1/16 luma MV numerators to 1/32 chroma
        // per axis, before splitting the signed integer and fractional parts.
        let (hpel_if_idx, motion_scale) = match (plane, unit.skip_planes) {
            (SkipPlane::Luma, Eligible::Luma | Eligible::All) => (Some(hpel), [1, 1]),
            (SkipPlane::Chroma, Eligible::All) => (None, [2 / sw as i32, 2 / sh as i32]),
            _ => return None,
        };
        let (list, motion) = unit.skip_motion()?;
        Some(Skip {
            slice_index: unit.slice_index,
            list,
            motion,
            bit_depth: format.depth,
            hpel_if_idx,
            motion_scale,
            point: [x, y],
            size: [self.coded_width / sw, self.coded_height / sh],
        })
    }
}

impl Skip {
    /// Supply final DPB samples in coded component coordinates. Identity axes
    /// load one position, fractional axes all eight (Y) or four (Cb, Cr).
    /// A missing read rejects the whole operation, including edge taps.
    pub fn predict(&self, read: impl FnMut(SkipTap) -> Option<u16>) -> Option<SkipPrediction> {
        match self.hpel_if_idx {
            Some(index) => self.filter(16, |p| rpr::luma_filter(p, index == 1), read),
            None => self.filter(32, rpr::chroma_filter, read),
        }
    }

    fn filter<const N: usize>(
        &self,
        denominator: u8,
        coefficients: impl Fn(usize) -> &'static [i16; N],
        mut read: impl FnMut(SkipTap) -> Option<u16>,
    ) -> Option<SkipPrediction> {
        if !(8..=16).contains(&self.bit_depth) {
            return None;
        }
        let [w, h] = self.size;
        let limits = [
            i32::try_from(w.checked_sub(1)?).ok()?,
            i32::try_from(h.checked_sub(1)?).ok()?,
        ];
        let mv = [
            self.motion.dx_16.checked_mul(self.motion_scale[0])?,
            self.motion.dy_16.checked_mul(self.motion_scale[1])?,
        ];
        let phase = mv.map(|v| v.rem_euclid(i32::from(denominator)) as u8);
        let integer = mv.map(|v| v.div_euclid(i32::from(denominator)));
        let [cx, cy] = phase.map(|p| coefficients(usize::from(p)));
        let origin = N / 2 - 1;
        let range = |d: usize| {
            if phase[d] == 0 {
                origin..origin + 1
            } else {
                0..N
            }
        };
        let position = |d: usize, i: usize| {
            let requested = self.point[d] as i32 + integer[d] + i as i32 - origin as i32;
            let at = requested.clamp(0, limits[d]) as u32;
            (requested, at)
        };
        let mut taps = [[0u16; N]; N];
        for j in range(1) {
            let (ry, y) = position(1, j);
            for i in range(0) {
                let (rx, x) = position(0, i);
                let sample = read(SkipTap {
                    requested: (rx, ry),
                    at: (x, y),
                    weights: [cx[i], cy[j]],
                })?;
                if u32::from(sample) >= 1 << self.bit_depth {
                    return None;
                }
                taps[j][i] = sample;
            }
        }
        let depth = u32::from(self.bit_depth);
        let interpolated = rpr::separable(cx, cy, (depth - 8).min(4), |i, j| taps[j][i]);
        let (value, fractional_bits) = rpr::uni_sample(interpolated, depth);
        Some(SkipPrediction {
            delta: mv,
            denominator,
            phase,
            interpolated,
            fractional_bits,
            value: value as u16,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxideav_h266::{
        inter::{
            MotionVector, predict_chroma_block, predict_luma_block_hpel, set_chroma_subsampling,
        },
        reconstruct::PicturePlane,
    };

    #[test]
    fn exact_native_samples_across_integer_half_and_fractional_edge_phases() {
        for depth in [8, 10, 12, 16] {
            let mut src = PicturePlane::filled_bd(9, 7, 0, depth);
            let mut dst = src.clone();
            for (i, sample) in src.samples.iter_mut().enumerate() {
                *sample = ((i * 199 + i * i * 23 + 17) % (1 << depth)) as u16;
            }
            for (x, y) in [(0, 0), (8, 6), (4, 3)] {
                let phases = [(-32, 0), (-16, 0), (13, 0), (0, -5), (-8, 8), (-1, -1)]
                    .into_iter()
                    .chain((0..32).map(|p| (p - 32, 31 - p)));
                for (dx, dy) in phases {
                    for (hpel_if_idx, motion_scale) in [
                        (Some(0), [1, 1]),
                        (Some(1), [1, 1]),
                        (None, [1, 1]),
                        (None, [1, 2]),
                        (None, [2, 2]),
                    ] {
                        let op = Skip {
                            slice_index: 0,
                            list: 1,
                            motion: Translation {
                                ref_idx: 0,
                                reference: VvcReferenceSource::Picture { id: (), poc: 0 },
                                dx_16: dx,
                                dy_16: dy,
                            },
                            bit_depth: depth as u8,
                            hpel_if_idx,
                            motion_scale,
                            point: [x, y],
                            size: [9, 7],
                        };
                        let mut taps = Vec::new();
                        let prediction = op
                            .predict(|tap| {
                                taps.push(tap);
                                assert_eq!(
                                    tap.at,
                                    (
                                        tap.requested.0.clamp(0, 8) as u32,
                                        tap.requested.1.clamp(0, 6) as u32
                                    )
                                );
                                Some(
                                    src.samples[tap.at.1 as usize * src.stride + tap.at.0 as usize],
                                )
                            })
                            .unwrap();
                        let mv = MotionVector { x: dx, y: dy };
                        let (mask, width) = if let Some(index) = hpel_if_idx {
                            predict_luma_block_hpel(&mut dst, x, y, 1, 1, &src, mv, index == 1)
                                .unwrap();
                            (15, 8)
                        } else {
                            set_chroma_subsampling(
                                2 / motion_scale[0] as u32,
                                2 / motion_scale[1] as u32,
                            );
                            predict_chroma_block(&mut dst, x, y, 1, 1, &src, mv).unwrap();
                            (31, 4)
                        };
                        let count = |m: i32| if m & mask == 0 { 1 } else { width };
                        let [mx, my] = prediction.delta;
                        assert_eq!(taps.len(), count(mx) * count(my));
                        assert_eq!(prediction.denominator, (mask + 1) as u8);
                        assert_eq!(prediction.phase, [mx, my].map(|v| (v & mask) as u8));
                        if taps.iter().any(|t| t.weights.contains(&0)) {
                            assert!(
                                op.predict(|t| (!t.weights.contains(&0)).then_some(0))
                                    .is_none()
                            );
                        }
                        assert_eq!(
                            prediction.value,
                            dst.samples[y as usize * dst.stride + x as usize]
                        );
                    }
                }
            }
        }
        set_chroma_subsampling(2, 2);
    }
}
