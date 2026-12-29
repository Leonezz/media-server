//! H.266 V4 §§8.5.2.13, 8.5.6.3.2, 8.5.6.3.4 and 8.5.6.6, Tables 27, 33.
//! Each leg uses a uniform translation. The picture, CU and point proofs
//! exclude filter writes, residuals and decoder-side motion refinements.
use super::{
    BlockMap, BlockMapError, Builder, CodingUnit, InterMotion, Mode, Rect, Result, Translation,
    VvcReferenceSource, reserve,
};
use crate::{VvcChromaFormat, access::CodedPicture, decode::rpr, output::VvcSliceReferences};
use oxideav_h266::inter::{
    ExplicitWpParams, ExplicitWpTables, MotionField, blend_bi_hp_into,
    explicit_weighted_sample_pred,
};
use oxideav_h266::{bdof::bdof_used_flag, dmvr::dmvr_used_flag, reconstruct::PicturePlane};

pub(super) struct Refinements {
    pub poc: i32,
    pub dmvr: bool,
    pub bdof: bool,
    pub sym_mvd: bool,
}

impl Refinements {
    // §§8.5.1, 8.5.6.1. The caller has proven two unscaled, unweighted,
    // translational lists with no CIIP. Match the walker's POC arithmetic
    // and conservative STRP treatment. Never use its pre-DMVR spatial
    // vectors to describe refined samples, even if the final value agrees.
    fn used(self, unit: &CodingUnit, [l0, l1]: [i32; 2]) -> bool {
        let symmetric = self.poc.wrapping_sub(l0) == l1.wrapping_sub(self.poc);
        let (w, h) = (unit.rect.width, unit.rect.height);
        dmvr_used_flag(
            self.dmvr,
            false,
            unit.merge,
            true,
            true,
            symmetric,
            true,
            true,
            0,
            false,
            self.sym_mvd,
            false,
            0,
            false,
            false,
            false,
            false,
            w,
            h,
            0,
        ) || (self.bdof
            && bdof_used_flag(
                false,
                true,
                true,
                symmetric,
                true,
                true,
                0,
                false,
                self.sym_mvd,
                false,
                0,
                false,
                false,
                false,
                false,
                w,
                h,
                false,
                false,
                0,
            ))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Eligible {
    None,
    Luma,
    All,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UniMode {
    /// cu_skip_flag is set, so cu_coded_flag is inferred to be zero.
    Skip,
    /// Non-merge AMVP with a proved zero cu_coded_flag.
    Amvp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UniPlane {
    Luma,
    Cb,
    Cr,
}

impl UniPlane {
    /// Maximum write distance on either side, in this component's samples.
    /// H.266 §§8.8.3.3, 8.8.3.6.7–10. The long filter can read one more
    /// sample than it writes.
    pub const fn deblocking_margin(self) -> u32 {
        match self {
            Self::Luma => 7,
            Self::Cb | Self::Cr => 3,
        }
    }

    // The smallest implicit transform limit is 32 luma samples, wider
    // than either pair of exclusion bands. A smaller CU may have no
    // observable interior at all, so do not allocate weight slots for it.
    fn has_interior(self, cu: super::Rect, (sw, sh): (u32, u32)) -> bool {
        let span = 2 * self.deblocking_margin();
        cu.width > span * sw && cu.height > span * sh
    }

    // §§7.3.11.9, 8.8.3.2–4. No SBT or prediction subblocks are
    // eligible. Even an uncoded CU has implicit transform boundaries at
    // MaxTbSizeY intervals. Include both sides of every possible edge,
    // regardless of bS, cross-tile permissions or coincident pixel values.
    fn outside_writes(
        self,
        cu: super::Rect,
        tb: u8,
        (x, y): (u32, u32),
        (sw, sh): (u32, u32),
    ) -> bool {
        let clear = |at: u32, start: u32, len: u32, sub: u32| {
            let offset = at - start;
            let side = u32::from(tb);
            let inside = offset % side;
            let margin = self.deblocking_margin() * sub;
            inside >= margin && (side - inside).min(len - offset) > margin
        };
        clear(x, cu.x, cu.width, sw) && clear(y, cu.y, cu.height, sh)
    }
}

/// Effective parameters used by §8.5.6.6.3 for this component.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UniWeight {
    /// A luma-only flag also routes chroma through explicit composition
    /// with its inferred identity parameters.
    pub signalled: bool,
    pub log2_denom: u32,
    pub weight: i32,
    /// Additive offset already scaled to the picture bit depth.
    pub offset: i32,
}

// One entry per selected (slice, list, refIdx), even when two slots
// resolve to the same DPB picture. No per-CU copy of the weight table.
#[derive(PartialEq, Eq)]
pub(super) struct WeightSlot {
    key: (usize, usize, u8),
    planes: [UniWeight; 3],
}

#[derive(Clone, Copy, Debug)]
pub struct UniPrediction {
    pub mode: UniMode,
    pub slice_index: usize,
    pub list: usize,
    pub motion: Translation,
    pub bit_depth: u8,
    /// Only luma has an alternative half-sample interpolation filter.
    pub hpel_if_idx: Option<u8>,
    weight: Option<UniWeight>,
    pair: bool,
    motion_scale: [i32; 2],
    point: [u32; 2],
    bounds: Rect,
}

#[derive(Clone, Copy, Debug)]
pub struct UniTap {
    /// Requested component coordinates before picture or subpicture edge extension.
    pub requested: (i32, i32),
    pub at: (u32, u32),
    /// Horizontal and vertical Table 27 or 33 entries, including zero weights.
    pub weights: [i16; 2],
}

#[derive(Clone, Copy, Debug)]
pub struct UniSample {
    pub filter: FilteredSample,
    pub value: u16,
}

/// High-precision output of one list. Combine both lists before rounding.
#[derive(Clone, Copy, Debug)]
pub struct FilteredSample {
    /// Signed displacement in the requested component's sample grid.
    /// The original spatial MV remains in 1/16 luma units on [UniPrediction].
    pub delta: [i32; 2],
    /// Motion and phase precision in the requested component's sample grid.
    pub denominator: u8,
    pub phase: [u8; 2],
    interpolated: i32,
    pub fractional_bits: u32,
    bit_depth: u8,
    pair_list: Option<u8>,
}

impl FilteredSample {
    pub fn interpolated(&self) -> i32 {
        self.interpolated
    }

    /// H.266 §8.5.6.6.2 (980). Both inputs must be unweighted.
    pub fn average(self, other: Self) -> Option<u16> {
        if (self.pair_list, other.pair_list) != (Some(0), Some(1))
            || self.bit_depth != other.bit_depth
            || self.denominator != other.denominator
        {
            return None;
        }
        let depth = u32::from(self.bit_depth);
        let mut sample = PicturePlane::filled_bd(1, 1, 0, depth);
        blend_bi_hp_into(
            &mut sample,
            0,
            0,
            1,
            1,
            &[self.interpolated],
            &[other.interpolated],
            0,
            depth,
        );
        sample.samples.first().copied()
    }
}

impl CodingUnit {
    fn translations(&self) -> Option<(UniMode, [Option<Translation>; 2])> {
        let mode = match (self.mode, self.skip, self.merge) {
            (Mode::Inter, true, true) => UniMode::Skip,
            (Mode::Inter, false, false) => UniMode::Amvp,
            _ => return None,
        };
        let InterMotion::Translational(lists) = self.motion else {
            return None;
        };
        if lists == [None; 2]
            || lists
                .iter()
                .flatten()
                .any(|mv| !matches!(mv.reference, VvcReferenceSource::Picture { .. }))
        {
            return None;
        }
        Some((mode, lists))
    }
}

impl Builder {
    // §§7.4.8, 8.5.6.3.2 and 8.5.6.3.4. Clipping precedes
    // interpolation. In-loop filtering permissions are independent.
    pub(super) fn bind_subpictures<S>(&mut self, au: &CodedPicture<'_, S>) -> Result<()> {
        let config = au.config();
        let Some(layout) = &config.sequence().subpictures else {
            return Ok(());
        };
        if layout.regions.len() <= 1
            || layout
                .regions
                .iter()
                .all(|r| r.sps_subpic_treated_as_pic_flag == Some(false))
        {
            return Ok(());
        }
        let count = au.slices().len();
        let free = self.budget.saturating_sub(self.index.retained_bytes());
        reserve(&mut self.index.clips, count, count, free)?;
        for slice in au.slices() {
            let (index, _) = slice
                .sh_subpic_id
                .and_then(|id| config.picture().slice_range(layout, id))
                .ok_or(BlockMapError::Inconsistent)?;
            let region = &layout.regions[index];
            let rect = if region.sps_subpic_treated_as_pic_flag == Some(false) {
                Rect {
                    x: 0,
                    y: 0,
                    width: self.width,
                    height: self.height,
                }
            } else {
                let [x, y, end_x, end_y] = region.bounds().map(|n| n * self.ctu);
                let width = end_x
                    .min(self.width)
                    .checked_sub(x)
                    .ok_or(BlockMapError::Inconsistent)?;
                let height = end_y
                    .min(self.height)
                    .checked_sub(y)
                    .ok_or(BlockMapError::Inconsistent)?;
                if width == 0 || height == 0 {
                    return Err(BlockMapError::Inconsistent);
                }
                Rect {
                    x,
                    y,
                    width,
                    height,
                }
            };
            self.index.clips.push(rect);
        }
        Ok(())
    }

    pub(super) fn eligible_planes<R>(
        &mut self,
        unit: &CodingUnit,
        references: &VvcSliceReferences<R>,
        weights: Option<&ExplicitWpTables>,
        single_tree: bool,
        field: &MotionField,
        refinements: Refinements,
    ) -> Result<Eligible> {
        let Some(format) = self.uni_format else {
            return Ok(Eligible::None);
        };
        let Some((_, lists)) = unit.translations() else {
            return Ok(Eligible::None);
        };
        if format.deblock_tb.is_some()
            && !UniPlane::Luma.has_interior(unit.rect, (1, 1))
            && !(single_tree
                && format.chroma != VvcChromaFormat::Monochrome
                && UniPlane::Cb.has_interior(unit.rect, format.chroma.units()))
        {
            return Ok(Eligible::None);
        }
        // §§7.4.9, 8.5.6.3 and 8.5.6.6.1. A shifted window can have
        // unit ratios. Check the effective scaling of the selected slot.
        if unit.hpel_if_idx.is_none_or(|i| i > 1)
            || lists.iter().enumerate().any(|(list, mv)| {
                mv.is_some_and(|mv| {
                    !references.lists[list]
                        .get(usize::from(mv.ref_idx))
                        .is_some_and(|r| r.active && r.scale.is_some_and(|s| !s.constraints_active))
                })
            })
            || field
                .get_at_luma(unit.rect.x as i32, unit.rect.y as i32)
                .bcw_idx
                != 0
        {
            return Ok(Eligible::None);
        }
        let (list, mv) = match lists {
            [Some(mv), None] => (0, mv),
            [None, Some(mv)] => (1, mv),
            [Some(a), Some(b)] => {
                let weighted = [a, b].into_iter().enumerate().any(|(list, mv)| {
                    weights
                        .and_then(|w| w.entry(list, i32::from(mv.ref_idx)))
                        .is_some_and(|w| w.luma_flag || w.chroma_flag)
                });
                let (Some(l0), Some(l1)) = (a.reference.poc(), b.reference.poc()) else {
                    return Ok(Eligible::None);
                };
                return Ok(if weighted || refinements.used(unit, [l0, l1]) {
                    Eligible::None
                } else if single_tree {
                    Eligible::All
                } else {
                    Eligible::Luma
                });
            }
            [None, None] => return Ok(Eligible::None),
        };
        // The decoder uses explicit chroma composition if either weight
        // is signalled. Chroma-only weights still use the default Y path.
        let idx = i32::from(mv.ref_idx);
        if let Some(weights) = weights
            && let Some(entry) = weights.entry(list, idx)
            && (entry.luma_flag || entry.chroma_flag)
        {
            if !matches!(format.depth, 8 | 10 | 12) || (!entry.luma_flag && !single_tree) {
                return Ok(if entry.luma_flag {
                    Eligible::None
                } else {
                    Eligible::Luma
                });
            }
            let key = (unit.slice_index, list, mv.ref_idx);
            if let Err(at) = self.index.weights.binary_search_by_key(&key, |s| s.key) {
                let free = self.budget.saturating_sub(self.index.retained_bytes());
                let slots = &mut self.index.weights;
                reserve(slots, slots.len() + 1, self.index.addresses.len(), free)?;
                let planes = std::array::from_fn(|c| {
                    let (signalled, log2_denom) = if c == 0 {
                        (entry.luma_flag, weights.luma_log2_denom)
                    } else {
                        (entry.chroma_flag, weights.chroma_log2_denom)
                    };
                    let params = weights.params(list, idx, c as u32, u32::from(format.depth));
                    UniWeight {
                        signalled,
                        log2_denom,
                        weight: params.weight,
                        offset: params.offset,
                    }
                });
                slots.insert(at, WeightSlot { key, planes });
            }
        }
        Ok(if single_tree {
            Eligible::All
        } else {
            Eligible::Luma
        })
    }
}

impl BlockMap {
    /// Query coded component coordinates. Only a physical, single-list,
    /// same-resolution prediction with a proved path to the final
    /// component sample is eligible. Explicit WP requires 8, 10 or 12 bits.
    pub fn uni_at(&self, plane: UniPlane, x: u32, y: u32) -> Option<UniPrediction> {
        match self.prediction_at(plane, x, y)? {
            [Some(leg), None] | [None, Some(leg)] => Some(leg),
            _ => None,
        }
    }

    /// Active prediction legs indexed by the original list. Two active
    /// lists require [FilteredSample::average], never per-list rounding.
    pub fn prediction_at(
        &self,
        plane: UniPlane,
        x: u32,
        y: u32,
    ) -> Option<[Option<UniPrediction>; 2]> {
        let format = self.uni_format?;
        let (sw, sh) = match plane {
            UniPlane::Luma => (1, 1),
            _ if format.chroma == VvcChromaFormat::Monochrome => return None,
            UniPlane::Cb | UniPlane::Cr => format.chroma.units(),
        };
        let luma = (x.checked_mul(sw)?, y.checked_mul(sh)?);
        let unit = self.at(luma.0, luma.1)?;
        if let Some(tb) = format.deblock_tb
            && !plane.outside_writes(unit.rect, tb, luma, (sw, sh))
        {
            return None;
        }
        let hpel = unit.hpel_if_idx.filter(|&index| index <= 1)?;
        // (606)–(607). Convert 1/16 luma MV numerators to 1/32 chroma
        // per axis, before splitting the signed integer and fractional parts.
        let (hpel_if_idx, motion_scale) = match (plane, unit.uni_planes) {
            (UniPlane::Luma, Eligible::Luma | Eligible::All) => (Some(hpel), [1, 1]),
            (UniPlane::Cb | UniPlane::Cr, Eligible::All) => (None, [2 / sw as i32, 2 / sh as i32]),
            _ => return None,
        };
        let clip = if self.index.clips.is_empty() {
            Rect {
                x: 0,
                y: 0,
                width: self.coded_width,
                height: self.coded_height,
            }
        } else {
            *self.index.clips.get(unit.slice_index)?
        };
        let (mode, lists) = unit.translations()?;
        Some(std::array::from_fn(|list| {
            let motion = lists[list]?;
            let key = (unit.slice_index, list, motion.ref_idx);
            let weight = self
                .index
                .weights
                .binary_search_by_key(&key, |s| s.key)
                .ok()
                .map(|i| self.index.weights[i].planes[plane as usize])
                .filter(|w| plane != UniPlane::Luma || w.signalled);
            Some(UniPrediction {
                mode,
                slice_index: unit.slice_index,
                list,
                motion,
                bit_depth: format.depth,
                hpel_if_idx,
                weight,
                pair: lists.iter().all(Option::is_some),
                motion_scale,
                point: [x, y],
                bounds: Rect {
                    x: clip.x / sw,
                    y: clip.y / sh,
                    width: clip.width.div_ceil(sw),
                    height: clip.height.div_ceil(sh),
                },
            })
        }))
    }
}

impl UniPrediction {
    /// A directional leg of a two-list average has no standalone output.
    pub fn is_bidirectional(&self) -> bool {
        self.pair
    }

    /// Present only when the decoder used explicit composition.
    pub fn weight(&self) -> Option<UniWeight> {
        self.weight
    }

    /// Supply final DPB samples in coded component coordinates. Identity axes
    /// load one position, fractional axes all eight (Y) or four (Cb, Cr).
    /// A missing read rejects the whole operation, including edge taps.
    pub fn predict(&self, read: impl FnMut(UniTap) -> Option<u16>) -> Option<UniSample> {
        if self.pair {
            return None;
        }
        let filter = self.interpolate(read)?;
        let depth = u32::from(self.bit_depth);
        let interpolated = filter.interpolated;
        let value = if let Some(w) = self.weight {
            let input = [interpolated];
            let params = ExplicitWpParams {
                weight: w.weight,
                offset: w.offset,
            };
            *explicit_weighted_sample_pred(
                1,
                1,
                (self.list == 0).then_some(&input[..]),
                (self.list == 1).then_some(&input[..]),
                self.list == 0,
                self.list == 1,
                w.log2_denom,
                params,
                params,
                depth,
            )
            .ok()?
            .first()?
        } else {
            rpr::uni_sample(interpolated, depth)
        };
        Some(UniSample {
            filter,
            value: value as u16,
        })
    }

    /// Read a single list without rounding or applying composition weights.
    pub fn interpolate(&self, read: impl FnMut(UniTap) -> Option<u16>) -> Option<FilteredSample> {
        match self.hpel_if_idx {
            Some(index) => self.filter(16, |p| rpr::luma_filter(p, index == 1), read),
            None => self.filter(32, rpr::chroma_filter, read),
        }
    }

    fn filter<const N: usize>(
        &self,
        denominator: u8,
        coefficients: impl Fn(usize) -> &'static [i16; N],
        mut read: impl FnMut(UniTap) -> Option<u16>,
    ) -> Option<FilteredSample> {
        if !(8..=16).contains(&self.bit_depth) {
            return None;
        }
        let Rect {
            x,
            y,
            width,
            height,
        } = self.bounds;
        let low = [x as i32, y as i32];
        let limits = [
            i32::try_from(x.checked_add(width.checked_sub(1)?)?).ok()?,
            i32::try_from(y.checked_add(height.checked_sub(1)?)?).ok()?,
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
            let at = requested.clamp(low[d], limits[d]) as u32;
            (requested, at)
        };
        let mut taps = [[0u16; N]; N];
        for j in range(1) {
            let (ry, y) = position(1, j);
            for i in range(0) {
                let (rx, x) = position(0, i);
                let sample = read(UniTap {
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
        let fractional_bits = rpr::uni_precision(depth);
        Some(FilteredSample {
            delta: mv,
            denominator,
            phase,
            interpolated,
            fractional_bits,
            bit_depth: self.bit_depth,
            pair_list: self.pair.then_some(self.list as u8),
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
                        let op = UniPrediction {
                            mode: UniMode::Skip,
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
                            weight: None,
                            pair: false,
                            motion_scale,
                            point: [x, y],
                            bounds: Rect {
                                x: 0,
                                y: 0,
                                width: 9,
                                height: 7,
                            },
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
                        let [mx, my] = prediction.filter.delta;
                        assert_eq!(taps.len(), count(mx) * count(my));
                        assert_eq!(prediction.filter.denominator, (mask + 1) as u8);
                        assert_eq!(prediction.filter.phase, [mx, my].map(|v| (v & mask) as u8));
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
