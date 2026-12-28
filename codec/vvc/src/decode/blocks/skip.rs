//! H.266 V4 §§8.5.6.3.2 and 8.5.6.6.2, Table 27. A verified skip CU
//! has no residual. A single translational list excludes DMVR, BDOF and
//! PROF. The picture admission proof excludes in-loop sample changes.
use super::{BlockMap, CodingUnit, InterMotion, Mode, Translation, VvcReferenceSource};
use crate::{decode::rpr, output::VvcSliceReferences};
use oxideav_h266::inter::ExplicitWpTables;

#[derive(Clone, Copy, Debug)]
pub struct LumaSkip {
    pub slice_index: usize,
    pub list: usize,
    pub motion: Translation,
    pub bit_depth: u8,
    pub hpel_if_idx: u8,
    point: [u32; 2],
    size: [u32; 2],
}

#[derive(Clone, Copy, Debug)]
pub struct LumaTap {
    /// Requested coordinates before picture-edge extension.
    pub requested: (i32, i32),
    pub at: (u32, u32),
    /// Horizontal and vertical Table 27 entries, including zero weights.
    pub weights: [i16; 2],
}

#[derive(Clone, Copy, Debug)]
pub struct LumaPrediction {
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

    pub(super) fn default_skip_luma<R>(
        &self,
        references: &VvcSliceReferences<R>,
        weights: Option<&ExplicitWpTables>,
    ) -> bool {
        let Some((list, mv)) = self.skip_motion() else {
            return false;
        };
        // §§7.4.9, 8.5.6.3 and 8.5.6.6.1. A shifted window can have
        // unit ratios. Chroma-only weights do not affect uni-predicted Y.
        references.lists[list]
            .get(usize::from(mv.ref_idx))
            .is_some_and(|r| r.active && r.scale.is_some_and(|s| !s.constraints_active))
            && weights.is_none_or(|w| {
                w.entry(list, i32::from(mv.ref_idx))
                    .is_some_and(|e| !e.luma_flag)
            })
    }
}

impl BlockMap {
    /// Only a physical, single-list, unweighted same-resolution prediction
    /// with a proved path to the final luma sample is eligible.
    pub fn skip_luma_at(&self, x: u32, y: u32) -> Option<LumaSkip> {
        let unit = self.at(x, y)?;
        let bit_depth = unit.skip_depth?.get();
        let (list, motion) = unit.skip_motion()?;
        Some(LumaSkip {
            slice_index: unit.slice_index,
            list,
            motion,
            bit_depth,
            hpel_if_idx: unit.hpel_if_idx.filter(|&index| index <= 1)?,
            point: [x, y],
            size: [self.coded_width, self.coded_height],
        })
    }
}

impl LumaSkip {
    /// Supply final DPB samples in coded luma coordinates. Identity axes
    /// load one position, fractional axes all eight, in row-major order.
    /// A missing read rejects the whole operation, including edge taps.
    pub fn predict(&self, mut read: impl FnMut(LumaTap) -> Option<u16>) -> Option<LumaPrediction> {
        if !(8..=16).contains(&self.bit_depth) {
            return None;
        }
        let [w, h] = self.size;
        let limits = [
            i32::try_from(w.checked_sub(1)?).ok()?,
            i32::try_from(h.checked_sub(1)?).ok()?,
        ];
        let mv = [self.motion.dx_16, self.motion.dy_16];
        let phase = mv.map(|v| (v & 15) as u8);
        let [cx, cy] = phase.map(|p| rpr::luma_filter(usize::from(p), self.hpel_if_idx == 1));
        let range = |d: usize| if phase[d] == 0 { 3..4 } else { 0..8 };
        let position = |d: usize, i: usize| {
            let requested = self.point[d] as i32 + (mv[d] >> 4) + i as i32 - 3;
            let at = requested.clamp(0, limits[d]) as u32;
            (requested, at)
        };
        let mut taps = [[0u16; 8]; 8];
        for j in range(1) {
            let (ry, y) = position(1, j);
            for i in range(0) {
                let (rx, x) = position(0, i);
                let sample = read(LumaTap {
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
        Some(LumaPrediction {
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
        inter::{MotionVector, predict_luma_block_hpel},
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
                for (dx, dy) in [(-16, 0), (13, 0), (0, -5), (-8, 8), (-1, -1)] {
                    for alternative in [false, true] {
                        let op = LumaSkip {
                            slice_index: 0,
                            list: 1,
                            motion: Translation {
                                ref_idx: 0,
                                reference: VvcReferenceSource::Picture { id: (), poc: 0 },
                                dx_16: dx,
                                dy_16: dy,
                            },
                            bit_depth: depth as u8,
                            hpel_if_idx: u8::from(alternative),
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
                        let count = |m: i32| if m & 15 == 0 { 1 } else { 8 };
                        assert_eq!(taps.len(), count(dx) * count(dy));
                        predict_luma_block_hpel(
                            &mut dst,
                            x,
                            y,
                            1,
                            1,
                            &src,
                            MotionVector { x: dx, y: dy },
                            alternative,
                        )
                        .unwrap();
                        assert_eq!(
                            prediction.value,
                            dst.samples[y as usize * dst.stride + x as usize]
                        );
                    }
                }
            }
        }
    }
}
