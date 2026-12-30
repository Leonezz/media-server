//! Validate the projected AV2 geometry without reproducing the decoder's
//! filter tables. Only the backend chooses the actual per-block filter.
use super::{
    Av2Translation, Blend, Contribution, MaskSample, Operation, Point, ReadRole, SampleRead,
    SubUnitId,
};
use serde::Serialize;

/// Resolved AV2 interpolation filter (§§5.20.7, 7.13.3.18).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Av2Filter {
    Regular,
    Smooth,
    Sharp,
    Bilinear,
}

impl Av2Filter {
    pub const ALL: [Self; 4] = [Self::Regular, Self::Smooth, Self::Sharp, Self::Bilinear];
}

/// Effective weight of one input for AV2 §7.13.3.14 implicit mask blending.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct Av2ImplicitMask {
    pub weight: u8,
    pub denominator: u8,
}

impl Av2ImplicitMask {
    pub const DENOMINATOR: u8 = 2;
}

/// One luma-derived difference weight. Both inputs carry the same mask_type flag.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct Av2DifferenceMask {
    pub weight: u8,
    pub denominator: u8,
    pub inverted: bool,
}

impl Av2DifferenceMask {
    pub const DENOMINATOR: u8 = 64;
}

/// AV2 §§7.13.3.27, 7.13.3.30. The decoder selects a fixed mask with
/// WedgeIndex and wedge_sign. The weight is per component and reference
/// after subsampling. No sample values are used to derive this mask.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct Av2WedgeMask {
    pub index: u8,
    pub inverted: bool,
    pub weight: u8,
    pub denominator: u8,
}

impl Av2WedgeMask {
    pub const DENOMINATOR: u8 = 64;
    const WEDGE_TYPES: u8 = 68;

    fn weights(self, other: Self) -> Option<[i64; 2]> {
        (self.index == other.index
            && self.index < Self::WEDGE_TYPES
            && self.inverted == other.inverted
            && self.denominator == Self::DENOMINATOR
            && other.denominator == Self::DENOMINATOR
            && self.weight.checked_add(other.weight) == Some(Self::DENOMINATOR))
        .then_some([self.weight, other.weight].map(i64::from))
    }
}

/// A skip candidate supplies an already resolved weight. It does not
/// imply that the transform was skipped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Av2CwpSource {
    Explicit,
    SkipCandidate,
}

/// One signed CWP numerator. AV2 permits extrapolation with -4 and 20.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct Av2Cwp {
    pub weight: i8,
    pub denominator: u8,
    pub source: Av2CwpSource,
}

impl Av2Cwp {
    pub const DENOMINATOR: u8 = 16;
}

/// Mutually exclusive departures from plain averaging (§7.13.3.14).
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Av2CompoundWeight {
    ImplicitMask(Av2ImplicitMask),
    DifferenceMask(Av2DifferenceMask),
    WedgeMask(Av2WedgeMask),
    Cwp(Av2Cwp),
}

/// AV2 §7.13.3.17. Picture dimensions are unpadded luma sizes. The
/// prediction block and its sampling grid use the selected component.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct Av2ScaledGrid {
    pub current_size: [u32; 2],
    pub reference_size: [u32; 2],
    pub block_origin: [u32; 2],
    pub block_size: [u32; 2],
    /// Signed reference position at the block origin, including phase rounding.
    pub start_1024: [i32; 2],
    /// Advance per output sample in 1/1024 of a reference component sample.
    pub step_1024: [u16; 2],
}

impl Av2ScaledGrid {
    fn matches_extent(size: [u32; 2], extent: [u32; 2], axes: [u8; 2]) -> bool {
        (0..2).all(|i| {
            let sub = i64::from(axes[i] / Av2Translation::DENOMINATOR);
            ((i64::from(size[i]) + 7) & !7) / sub == i64::from(extent[i])
        })
    }

    // Both affine and translational prediction derive these ratios from the
    // coded luma dimensions, never from the padded component extents.
    fn axis_scale(current: i64, reference: i64, point_luma: i64) -> Option<(i64, i64)> {
        if point_luma >= current || reference > 2 * current || current > 16 * reference {
            return None;
        }
        let scale = ((reference << 14) + current / 2) / current;
        Some((scale, (scale + 8) >> 4))
    }

    /// Check the reported geometry independently of the filter. The scale
    /// applies once at the leaf origin. Its rounded step spans all kernel calls.
    fn anchor(
        self,
        prediction: &Av2SamplePrediction,
        coded: Point,
        axes: [u8; 2],
    ) -> Option<[i64; 2]> {
        if self.current_size == self.reference_size
            || !Self::matches_extent(self.reference_size, prediction.reference_extent, axes)
        {
            return None;
        }
        // AV2 Table 6.22. Recover luma dimensions before checking the
        // large shapes. A clipped edge still uses the full prediction grid.
        let luma = [0, 1].map(|i| {
            u64::from(self.block_size[i]) * u64::from(axes[i] / Av2Translation::DENOMINATOR)
        });
        if !matches!(
            luma,
            [4 | 8 | 16 | 32 | 64, 4 | 8 | 16 | 32 | 64]
                | [64, 128]
                | [128, 64 | 128 | 256]
                | [256, 128 | 256]
        ) {
            return None;
        }
        let mut anchor = [0; 2];
        for i in 0..2 {
            let current = i64::from(self.current_size[i]);
            let reference = i64::from(self.reference_size[i]);
            let sub = i64::from(axes[i] / Av2Translation::DENOMINATOR);
            let point = i64::from([coded.0, coded.1][i]);
            let origin = i64::from(self.block_origin[i]);
            let size = i64::from(self.block_size[i]);
            if origin * sub % 4 != 0 || !(origin..origin + size).contains(&point) {
                return None;
            }
            let (scale, step) = Self::axis_scale(current, reference, point * sub)?;
            let mv = i64::from(prediction.delta[i]) * 16 / i64::from(axes[i]);
            let centered = (16 * origin + mv + 8) * scale - (8 << 14);
            let start = centered.signum() * ((centered.abs() + 128) >> 8) + 32;
            let position = start + (point - origin) * step;
            if start != i64::from(self.start_1024[i])
                || step != i64::from(self.step_1024[i])
                || (position >> 6) & 15 != i64::from(prediction.phase_16[i])
            {
                return None;
            }
            anchor[i] = position >> 10;
        }
        Some(anchor)
    }
}

/// Provenance of the affine model selected for this prediction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Av2AffineSource {
    Local,
    Global,
}

/// The same luma leaf may use a different filter on the chroma planes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kernel")]
pub enum Av2WarpKernel {
    #[serde(rename = "affine_8x8")]
    Affine8x8 { shear: [i16; 4] },
    #[serde(rename = "extended_4x4")]
    Extended4x4 {
        phase_64: [u8; 2],
        bounds: [[u32; 2]; 2],
        step_1024: [u16; 2],
    },
}

/// One affine prediction from AV2 §§7.13.3.19–21. Coordinates and
/// half-open reference bounds refer to the requested component.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Av2AffinePrediction {
    pub ref_idx: u8,
    pub slot: u8,
    pub source_unit: SubUnitId,
    pub source: Av2AffineSource,
    pub matrix: [i32; 6],
    /// Unpadded luma dimensions used by the native projection.
    pub current_size: [u32; 2],
    pub reference_size: [u32; 2],
    pub unit_origin: [u32; 2],
    #[serde(flatten)]
    pub kernel: Av2WarpKernel,
    pub reference_extent: [u32; 2],
    pub coefficient_denominator: u8,
    /// Clipped sample for a single reference, signed Q4 for a compound input.
    pub interpolated: i32,
}

// Both predictors keep four fractional bits after the horizontal pass.
// Only a single-reference prediction is rounded to a clipped sample here.
fn filtered_value(total: i64, denominator: u8, bit_depth: u8, fractional_bits: u8) -> Option<i64> {
    let shift = denominator.ilog2() as u8 + Av2SamplePrediction::COMPOUND_BITS;
    let bits = match fractional_bits {
        0 | Av2SamplePrediction::COMPOUND_BITS => shift - fractional_bits,
        _ => return None,
    };
    let rounded = (total + (1 << (bits - 1))) >> bits;
    Some(if fractional_bits == 0 {
        rounded.clamp(0, (1 << bit_depth) - 1)
    } else {
        rounded
    })
}

impl Av2AffinePrediction {
    pub const COEFFICIENT_DENOMINATOR: u8 = 128;

    /// Check the reported footprint and the two rounding stages against
    /// the actual reads. The decoder alone derives the model and filters.
    pub(super) fn matches(
        &self,
        coded: Point,
        axes: [u8; 2],
        bit_depth: u8,
        reads: &[SampleRead],
        fractional_bits: u8,
    ) -> bool {
        if self.coefficient_denominator != Self::COEFFICIENT_DENOMINATOR
            || !matches!(bit_depth, 8 | 10)
            || !Av2ScaledGrid::matches_extent(self.reference_size, self.reference_extent, axes)
        {
            return false;
        }
        let scaled = self.reference_size != self.current_size;
        let (side, width, height, bounds) = match self.kernel {
            Av2WarpKernel::Affine8x8 { .. } if scaled => return false,
            Av2WarpKernel::Affine8x8 { .. } => (8, 8, 8, self.reference_extent.map(|n| [0, n])),
            Av2WarpKernel::Extended4x4 {
                phase_64, bounds, ..
            } => {
                if phase_64.iter().any(|&p| p >= 64) {
                    return false;
                }
                let width = if phase_64[0] == 0 { 1 } else { 8 };
                // At vertical phase zero a scaled kernel still fetches
                // eight rows. Both steps can round to unity.
                let height = if phase_64[1] == 0 && !scaled { 1 } else { 8 };
                (4, width, height, bounds)
            }
        };
        if reads.len() != width * height {
            return false;
        }
        for (i, pos) in [coded.0, coded.1].into_iter().enumerate() {
            let sub = i64::from(axes[i] / Av2Translation::DENOMINATOR);
            let Some((_, step)) = Av2ScaledGrid::axis_scale(
                i64::from(self.current_size[i]),
                i64::from(self.reference_size[i]),
                i64::from(pos) * sub,
            ) else {
                return false;
            };
            if let Av2WarpKernel::Extended4x4 { step_1024, .. } = self.kernel
                && i64::from(step_1024[i]) != step
            {
                return false;
            }
            let [lo, hi] = bounds[i];
            if lo >= hi
                || hi > self.reference_extent[i]
                || pos
                    .checked_sub(self.unit_origin[i])
                    .is_none_or(|v| v >= side)
            {
                return false;
            }
        }
        let requested = |r: &SampleRead| {
            r.extended_from
                .map_or([i64::from(r.at.0), i64::from(r.at.1)], |(x, y)| {
                    [i64::from(x), i64::from(y)]
                })
        };
        let [left, top] = requested(&reads[0]);
        let norm = i64::from(Self::COEFFICIENT_DENOMINATOR);
        let mut total = 0_i64;
        let mut vertical = 0_i64;
        let mut first_filter = None;
        for (j, row) in reads.chunks_exact(width).enumerate() {
            let mut filter = [0_i16; 8];
            let mut horizontal = 0_i64;
            let mut weight = 0_i64;
            let mut wy = None;
            for (i, read) in row.iter().enumerate() {
                let point = [left + i as i64, top + j as i64];
                let actual = [i64::from(read.at.0), i64::from(read.at.1)];
                if requested(read) != point
                    || read.extended_from.is_some() != (point != actual)
                    || read.value >= 1 << bit_depth
                    || (0..2).any(|axis| {
                        let [lo, hi] = bounds[axis].map(i64::from);
                        point[axis].clamp(lo, hi - 1) != actual[axis]
                    })
                {
                    return false;
                }
                match read.role {
                    ReadRole::LoadedOnly => {}
                    ReadRole::Fir([x, y]) => {
                        filter[i] = x;
                        let [x, y] = [x, y].map(i64::from);
                        if x == 0
                            || y == 0
                            || x.abs() > norm
                            || y.abs() > norm
                            || wy.replace(y).is_some_and(|old| old != y)
                        {
                            return false;
                        }
                        horizontal += x * i64::from(read.value);
                        weight += x;
                    }
                    _ => return false,
                }
            }
            if let Av2WarpKernel::Extended4x4 { phase_64, .. } = self.kernel {
                // Extended warp reuses one horizontal filter across the
                // active rows. The 8x8 kernel can shear them independently.
                if phase_64[1] == 0 && height == 8 && wy != (j == 3).then_some(norm) {
                    return false;
                }
                if wy.is_some() && *first_filter.get_or_insert(filter) != filter {
                    return false;
                }
            }
            if let Some(y) = wy {
                if weight != norm {
                    return false;
                }
                total += ((horizontal + 4) >> 3) * y;
                vertical += y;
            }
        }
        vertical == norm
            && filtered_value(
                total,
                self.coefficient_denominator,
                bit_depth,
                fractional_bits,
            ) == Some(i64::from(self.interpolated))
    }
}

/// A single filtered prediction or one unrounded input of a compound prediction.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct Av2SamplePrediction {
    pub ref_idx: u8,
    pub slot: u8,
    pub source_unit: SubUnitId,
    /// Signed eighths of a luma sample, including on the chroma planes.
    pub delta: [i32; 2],
    pub denominator: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub component_denominators: Option<[u8; 2]>,
    /// Integer compound inputs have no interpolation filter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filter: Option<Av2Filter>,
    /// Non-negative sixteenths of a sample on this plane.
    pub phase_16: [u8; 2],
    /// Scale of each signed FIR axis.
    pub coefficient_denominator: u8,
    /// In sample units for a single prediction. For a compound input the
    /// signed value retains the operation's fractional bits, before clipping.
    pub interpolated: i32,
    /// Reference plane extent used for extension, before visible cropping.
    pub reference_extent: [u32; 2],
}

impl Av2SamplePrediction {
    pub const COEFFICIENT_DENOMINATOR: u8 = 64;
    // AV2 §7.13.3.16 for compound inputs at the supported 8 and 10 bits.
    pub(super) const COMPOUND_BITS: u8 = 4;

    fn start(&self, coded: Point, axes: [u8; 2]) -> [i64; 2] {
        std::array::from_fn(|i| {
            i64::from([coded.0, coded.1][i])
                + i64::from(self.delta[i].div_euclid(i32::from(axes[i])))
        })
    }

    // The two legs predict one MC unit. Each scaled grid is also checked
    // against its own source and taps in matches(). A plain input uses the
    // aligned current picture dimensions, even when the other leg is scaled.
    fn compatible_grids(
        &self,
        other: &Self,
        scales: [Option<Av2ScaledGrid>; 2],
        axes: [u8; 2],
    ) -> bool {
        let same_source = self.source_unit == other.source_unit;
        match scales {
            [None, None] => self.reference_extent == other.reference_extent,
            [Some(a), Some(b)] => {
                a.current_size == b.current_size
                    && a.block_origin == b.block_origin
                    && a.block_size == b.block_size
                    && (!same_source || a.reference_size == b.reference_size)
            }
            [Some(grid), None] | [None, Some(grid)] => {
                let plain = if scales[0].is_none() { self } else { other };
                !same_source
                    && Av2ScaledGrid::matches_extent(
                        grid.current_size,
                        plain.reference_extent,
                        axes,
                    )
            }
        }
    }

    /// AV2 §7.13.3.30. Verify the unrounded luma inputs before reducing
    /// their individual, already inverted masks on the chroma grid.
    pub(super) fn chroma_mask(
        inputs: &[Contribution; 2],
        luma: &[MaskSample],
        coded: Point,
        axes: [u8; 2],
        bit_depth: u8,
    ) -> Option<u8> {
        let [w, h] = axes.map(|axis| u32::from(axis / Av2Translation::DENOMINATOR));
        let n = w * h;
        if !matches!(n, 1 | 2 | 4) || luma.len() != n as usize {
            return None;
        }
        let mut sum = 0;
        for (i, point) in (0..n).zip(luma) {
            if point.at
                != (
                    coded.0.checked_mul(w)?.checked_add(i % w)?,
                    coded.1.checked_mul(h)?.checked_add(i / w)?,
                )
                || !matches!(
                    Self::compound_blend(
                        &point.inputs,
                        point.at,
                        [Av2Translation::DENOMINATOR; 2],
                        bit_depth,
                        point.value,
                        None
                    ),
                    Some(Blend::DifferenceMask)
                )
            {
                return None;
            }
            for (index, (uv, y)) in inputs.iter().zip(&point.inputs).enumerate() {
                let masked = |op| match op {
                    Operation::Av2CompoundTranslation {
                        weighting: Some(Av2CompoundWeight::DifferenceMask(mask)),
                        scale,
                        prediction,
                        ..
                    } => Some((mask, scale, prediction)),
                    _ => None,
                };
                let (color, grid, a) = masked(uv.operation)?;
                let (mask, luma_grid, b) = masked(y.operation)?;
                if color.inverted != mask.inverted
                    || uv.reference != y.reference
                    || (a.source_unit, a.ref_idx, a.slot, a.delta)
                        != (b.source_unit, b.ref_idx, b.slot, b.delta)
                    || a.filter.zip(b.filter).is_some_and(|(x, y)| x != y)
                {
                    return None;
                }
                for (axis, factor) in [w, h].into_iter().enumerate() {
                    if a.reference_extent[axis].checked_mul(factor)? != b.reference_extent[axis] {
                        return None;
                    }
                    match (grid, luma_grid) {
                        (None, None) => {}
                        (Some(c), Some(y))
                            if c.current_size == y.current_size
                                && c.reference_size == y.reference_size
                                && c.block_origin[axis].checked_mul(factor)?
                                    == y.block_origin[axis]
                                && c.block_size[axis].checked_mul(factor)?
                                    == y.block_size[axis] => {}
                        _ => return None,
                    }
                }
                if index == 0 {
                    sum += u32::from(mask.weight);
                }
            }
        }
        Some(((sum + n / 2) / n) as u8)
    }

    // §§7.13.3.16, 7.13.3.19–21. A global warp can share a DPB
    // slot with a different local reference, even a translation. Local
    // compound warp uses two separately fitted models and distinct indices.
    fn affine_blend(
        pair: &[Contribution; 2],
        first: usize,
        axes: [u8; 2],
        bit_depth: u8,
        value: u16,
    ) -> Option<Blend> {
        let Operation::Av2CompoundAffine {
            ref_list,
            wedge_mask,
            prediction: warp,
            ..
        } = pair[first].operation
        else {
            return None;
        };
        if usize::from(ref_list) != first {
            return None;
        }
        let second = 1 - first;
        let (other, other_mask) = match pair[second].operation {
            Operation::Av2CompoundAffine {
                ref_list,
                prediction: p,
                wedge_mask: other_mask,
                ..
            } if usize::from(ref_list) == second => {
                if warp.source != p.source
                    || warp.current_size != p.current_size
                    || (warp.slot == p.slot && warp.source_unit != p.source_unit)
                    || (warp.source_unit == p.source_unit
                        && warp.reference_size != p.reference_size)
                    || (warp.ref_idx == p.ref_idx
                        && (warp.source != Av2AffineSource::Global
                            || warp != p
                            || pair[first].reads != pair[second].reads))
                {
                    return None;
                }
                (p.interpolated, other_mask)
            }
            Operation::Av2CompoundTranslation {
                ref_list,
                weighting,
                scale,
                prediction: p,
                ..
            } if usize::from(ref_list) == second => {
                let same = warp.source_unit == p.source_unit;
                if warp.source != Av2AffineSource::Global
                    || warp.ref_idx == p.ref_idx
                    || (warp.slot == p.slot && !same)
                    || match scale {
                        Some(grid) => {
                            grid.current_size != warp.current_size
                                || (same && grid.reference_size != warp.reference_size)
                        }
                        None => {
                            (same && warp.reference_size != warp.current_size)
                                || !Av2ScaledGrid::matches_extent(
                                    warp.current_size,
                                    p.reference_extent,
                                    axes,
                                )
                        }
                    }
                {
                    return None;
                }
                let mask = match weighting {
                    None => None,
                    Some(Av2CompoundWeight::WedgeMask(mask)) => Some(mask),
                    _ => return None,
                };
                (p.interpolated, mask)
            }
            _ => return None,
        };
        let (blend, weights, denominator) = match (wedge_mask, other_mask) {
            (None, None) => (Blend::EqualAverage, [1, 1], 2),
            (Some(a), Some(b)) => (Blend::WedgeMask, a.weights(b)?, Av2WedgeMask::DENOMINATOR),
            _ => return None,
        };
        Self::blended(
            [warp.interpolated, other],
            weights,
            denominator,
            bit_depth,
            value,
        )
        .then_some(blend)
    }

    /// AV2 §7.13.3.14. The outer rounding intervals include clipping.
    fn blended(
        inputs: [i32; 2],
        weights: [i64; 2],
        denominator: u8,
        bit_depth: u8,
        value: u16,
    ) -> bool {
        let max = (1u16 << bit_depth) - 1;
        let unit = i64::from(denominator) << Self::COMPOUND_BITS;
        let half = unit / 2;
        let center = i64::from(value) * unit;
        let [x, y] = inputs.map(i64::from);
        let sum = x * weights[0] + y * weights[1];
        value <= max
            && (value == 0 || sum >= center - half)
            && (value == max || sum < center + half)
    }

    pub(super) fn compound_blend(
        pair: &[Contribution; 2],
        coded: Point,
        axes: [u8; 2],
        bit_depth: u8,
        value: u16,
        chroma_mask: Option<u8>,
    ) -> Option<Blend> {
        if !matches!(bit_depth, 8 | 10) {
            return None;
        }
        if let Some(first) = pair
            .iter()
            .position(|p| matches!(p.operation, Operation::Av2CompoundAffine { .. }))
        {
            if chroma_mask.is_some() {
                return None;
            }
            return Self::affine_blend(pair, first, axes, bit_depth, value);
        }
        let [
            Operation::Av2CompoundTranslation {
                ref_list: 0,
                weighting: first,
                scale: first_scale,
                prediction: x,
                ..
            },
            Operation::Av2CompoundTranslation {
                ref_list: 1,
                weighting: second,
                scale: second_scale,
                prediction: y,
                ..
            },
        ] = pair.each_ref().map(|leg| leg.operation)
        else {
            return None;
        };
        let scales = [first_scale, second_scale];
        if (x.ref_idx == y.ref_idx && x.slot != y.slot)
            || (x.slot == y.slot && x.source_unit != y.source_unit)
            || !x.compatible_grids(&y, scales, axes)
            || x.filter.zip(y.filter).is_some_and(|(a, b)| a != b)
        {
            return None;
        }
        use Av2CompoundWeight::{Cwp, DifferenceMask, ImplicitMask, WedgeMask};
        let (blend, weights, denominator) = match [first, second] {
            [None, None] => (Blend::EqualAverage, [1, 1], 2),
            [Some(ImplicitMask(a)), Some(ImplicitMask(b))]
                if scales.iter().all(Option::is_none)
                    && a.denominator == Av2ImplicitMask::DENOMINATOR
                    && b.denominator == Av2ImplicitMask::DENOMINATOR =>
            {
                // The border test uses the integer anchor before FIR
                // support and edge extension, even for a zero-weight input.
                let on_screen = |p: &Self| {
                    let start = p.start(coded, axes);
                    (0..2).all(|i| (0..i64::from(p.reference_extent[i])).contains(&start[i]))
                };
                let visible = [on_screen(&x), on_screen(&y)];
                let weights = [a.weight, b.weight];
                match weights {
                    [0, 2] if visible == [false, true] => {}
                    [2, 0] if visible == [true, false] => {}
                    [1, 1] if visible[0] == visible[1] => {}
                    _ => return None,
                }
                (
                    Blend::ImplicitMask,
                    weights.map(i64::from),
                    Av2ImplicitMask::DENOMINATOR,
                )
            }
            [Some(WedgeMask(a)), Some(WedgeMask(b))] if chroma_mask.is_none() => {
                (Blend::WedgeMask, a.weights(b)?, Av2WedgeMask::DENOMINATOR)
            }
            [Some(DifferenceMask(a)), Some(DifferenceMask(b))]
                if a.inverted == b.inverted
                    && a.denominator == Av2DifferenceMask::DENOMINATOR
                    && b.denominator == Av2DifferenceMask::DENOMINATOR =>
            {
                // §7.13.3.28 rounds the absolute difference once, before
                // dividing by 16. Check the observed mask even if another
                // weighting would happen to give the same output value.
                let unit = i64::from(Av2DifferenceMask::DENOMINATOR);
                let first = if let Some(mask) = chroma_mask {
                    i64::from(mask)
                } else {
                    let diff = (i64::from(x.interpolated) - i64::from(y.interpolated)).abs();
                    let shift = bit_depth - 8 + Self::COMPOUND_BITS;
                    let rounded = (diff + (1 << (shift - 1))) >> shift;
                    let m = (38 + rounded / 16).min(unit);
                    if a.inverted { unit - m } else { m }
                };
                let weights = [a.weight, b.weight].map(i64::from);
                if weights != [first, unit - first] {
                    return None;
                }
                (
                    Blend::DifferenceMask,
                    weights,
                    Av2DifferenceMask::DENOMINATOR,
                )
            }
            [Some(Cwp(a)), Some(Cwp(b))]
                if a.source == b.source
                    && a.denominator == Av2Cwp::DENOMINATOR
                    && b.denominator == Av2Cwp::DENOMINATOR
                    && i16::from(a.weight) + i16::from(b.weight) == i16::from(Av2Cwp::DENOMINATOR)
                    // The smaller numerator of each non-equal pair in
                    // Cwp_Weighting_Factor (§5.20.7).
                    && matches!(a.weight.min(b.weight), -4 | 4 | 6) =>
            {
                (
                    Blend::Cwp,
                    [a.weight, b.weight].map(i64::from),
                    Av2Cwp::DENOMINATOR,
                )
            }
            _ => return None,
        };
        Self::blended(
            [x.interpolated, y.interpolated],
            weights,
            denominator,
            bit_depth,
            value,
        )
        .then_some(blend)
    }

    pub(super) fn matches(
        &self,
        coded: Point,
        axes: [u8; 2],
        bit_depth: u8,
        reads: &[SampleRead],
        scale: Option<Av2ScaledGrid>,
        fractional_bits: u8,
    ) -> bool {
        let integer = scale.is_none() && self.phase_16 == [0, 0];
        if self.reference_extent.contains(&0)
            || !matches!(bit_depth, 8 | 10)
            || integer != self.filter.is_none()
            || self.coefficient_denominator != Self::COEFFICIENT_DENOMINATOR
        {
            return false;
        }
        let span = if self.filter == Some(Av2Filter::Bilinear) {
            2
        } else {
            8
        };
        let (mut origin, [w, h]) = if let Some(grid) = scale {
            let Some(anchor) = grid.anchor(self, coded, axes) else {
                return false;
            };
            // The scaled ring fills all eight rows, even at vertical
            // phase zero. Scaled bilinear always loads a 2x2 footprint.
            let width = if span == 8 && self.phase_16[0] == 0 {
                1
            } else {
                span
            };
            (anchor, [width, span])
        } else {
            for i in 0..2 {
                let units = i32::from(axes[i]);
                let phase = self.delta[i].rem_euclid(units) * 16 / units;
                if phase != i32::from(self.phase_16[i])
                    || [coded.0, coded.1][i] >= self.reference_extent[i]
                {
                    return false;
                }
            }
            (
                self.start(coded, axes),
                self.phase_16.map(|p| if p == 0 { 1 } else { span }),
            )
        };
        if reads.len() != w * h {
            return false;
        }
        for (base, count) in origin.iter_mut().zip([w, h]) {
            if count == 8 {
                *base -= 3;
            }
        }
        let mut weights = [[0i16; 8]; 2];
        for (index, read) in reads.iter().enumerate() {
            let pos = [index % w, index / w];
            let requested = (origin[0] + pos[0] as i64, origin[1] + pos[1] as i64);
            let [width, height] = self.reference_extent.map(i64::from);
            let actual = (
                requested.0.clamp(0, width - 1),
                requested.1.clamp(0, height - 1),
            );
            if actual != (i64::from(read.at.0), i64::from(read.at.1))
                || read
                    .extended_from
                    .map(|(x, y)| (i64::from(x), i64::from(y)))
                    != (actual != requested).then_some(requested)
                || read.value >= 1u16 << bit_depth
            {
                return false;
            }
            if integer {
                return fractional_bits == Self::COMPOUND_BITS
                    && read.role == ReadRole::IntegerSample
                    && self.interpolated == i32::from(read.value) << Self::COMPOUND_BITS;
            }
            match read.role {
                ReadRole::Fir(pair) => {
                    for i in 0..2 {
                        let old = &mut weights[i][pos[i]];
                        let weight = pair[i];
                        if weight == 0
                            || weight.unsigned_abs() > u16::from(self.coefficient_denominator)
                            || (*old != 0 && *old != weight)
                            || (span == 2 && weight < 0)
                        {
                            return false;
                        }
                        *old = weight;
                    }
                }
                ReadRole::LoadedOnly
                    if span == 8
                        || (scale.is_some()
                            && (0..2).any(|i| self.phase_16[i] == 0 && pos[i] == 1)) => {}
                _ => return false,
            }
        }
        // A zero phase selects only the center even when other taps were loaded.
        for (i, count) in [w, h].into_iter().enumerate() {
            if self.phase_16[i] == 0 {
                let mut identity = [0; 8];
                identity[if count == 8 { 3 } else { 0 }] = i16::from(self.coefficient_denominator);
                if weights[i] != identity {
                    return false;
                }
            }
        }
        // The active support is the Cartesian product of nonzero weights.
        // Neither a missing input nor an invented causal edge is valid.
        if !weights
            .iter()
            .all(|axis| axis.iter().sum::<i16>() == i16::from(self.coefficient_denominator))
            || !reads.iter().enumerate().all(|(i, read)| {
                (read.role == ReadRole::LoadedOnly)
                    == (weights[0][i % w] == 0 || weights[1][i / w] == 0)
            })
        {
            return false;
        }
        let mut total = 0_i64;
        for (row, &y) in reads.chunks_exact(w).zip(&weights[1]) {
            let dot = row
                .iter()
                .zip(&weights[0])
                .map(|(r, &x)| i64::from(r.value) * i64::from(x))
                .sum::<i64>();
            total += ((dot + 2) >> 2) * i64::from(y);
        }
        filtered_value(
            total,
            self.coefficient_denominator,
            bit_depth,
            fractional_bits,
        ) == Some(i64::from(self.interpolated))
    }
}

#[cfg(test)]
mod affine_tests {
    use super::*;

    // Constant reference samples keep the result unchanged even when the
    // support is misplaced or the horizontal coefficients change by row.
    fn footprint(kernel: Av2WarpKernel) -> (Av2AffinePrediction, Vec<SampleRead>) {
        let plan = Av2AffinePrediction {
            ref_idx: 0,
            slot: 0,
            source_unit: SubUnitId(1),
            source: Av2AffineSource::Global,
            matrix: [0, 0, 1 << 16, 0, 0, 1 << 16],
            current_size: [16; 2],
            reference_size: [8; 2],
            unit_origin: [8, 0],
            kernel,
            reference_extent: [8, 8],
            coefficient_denominator: 128,
            interpolated: 12,
        };
        let reads = (0..64)
            .map(|i| SampleRead {
                at: (i % 8, i / 8),
                value: 12,
                extended_from: None,
                role: ReadRole::LoadedOnly,
            })
            .collect();
        (plan, reads)
    }

    fn scaled(phase_y: u8) -> Av2WarpKernel {
        Av2WarpKernel::Extended4x4 {
            phase_64: [32, phase_y],
            bounds: [[0, 8]; 2],
            step_1024: [512; 2],
        }
    }

    #[test]
    fn scaled_zero_vertical_phase_uses_only_the_centre_row() {
        let (plan, mut reads) = footprint(scaled(0));
        reads[27].role = ReadRole::Fir([64, 128]);
        reads[28].role = ReadRole::Fir([64, 128]);
        assert!(plan.matches((8, 0), [8; 2], 8, &reads, 0));
        reads[27].role = ReadRole::LoadedOnly;
        reads[28].role = ReadRole::LoadedOnly;
        reads[35].role = ReadRole::Fir([64, 128]);
        reads[36].role = ReadRole::Fir([64, 128]);
        assert!(!plan.matches((8, 0), [8; 2], 8, &reads, 0));
    }

    #[test]
    fn extended_warp_uses_the_same_horizontal_filter_on_every_active_row() {
        let (mut plan, mut reads) = footprint(scaled(32));
        for i in [27, 28, 35, 36] {
            reads[i].role = ReadRole::Fir([64, 64]);
        }
        assert!(plan.matches((8, 0), [8; 2], 8, &reads, 0));
        reads[35].role = ReadRole::Fir([63, 64]);
        reads[36].role = ReadRole::Fir([65, 64]);
        assert!(!plan.matches((8, 0), [8; 2], 8, &reads, 0));
        reads[35].role = ReadRole::LoadedOnly;
        reads[36].role = ReadRole::Fir([128, 64]);
        assert!(!plan.matches((8, 0), [8; 2], 8, &reads, 0));
        plan.kernel = Av2WarpKernel::Affine8x8 { shear: [32; 4] };
        plan.reference_extent[0] = 16;
        plan.reference_size = plan.reference_extent;
        plan.current_size = plan.reference_extent;
        assert!(plan.matches((8, 0), [8; 2], 8, &reads, 0));
    }

    #[test]
    fn unscaled_affine_needs_the_current_point_inside_the_reference_grid() {
        let (mut plan, mut reads) = footprint(Av2WarpKernel::Affine8x8 { shear: [0; 4] });
        reads[27].role = ReadRole::Fir([128, 128]);
        assert!(!plan.matches((8, 0), [8; 2], 8, &reads, 0));
        plan.reference_extent[0] = 16;
        plan.reference_size = plan.reference_extent;
        plan.current_size = plan.reference_extent;
        assert!(plan.matches((8, 0), [8; 2], 8, &reads, 0));
    }

    #[test]
    fn warp_steps_follow_unpadded_sizes_even_if_padding_hides_the_change() {
        let (mut p, mut reads) = footprint(scaled(32));
        for i in [27, 28, 35, 36] {
            reads[i].role = ReadRole::Fir([64, 64]);
        }
        assert!(p.matches((8, 0), [8; 2], 8, &reads, 0));
        p.reference_size[0] = 7;
        assert!(!p.matches((8, 0), [8; 2], 8, &reads, 0));
        p.reference_size[0] = 8;
        p.current_size[1] = 15;
        assert!(!p.matches((8, 0), [8; 2], 8, &reads, 0));
        p.current_size[1] = 16;
        assert!(!p.matches((8, 0), [16, 8], 8, &reads, 0));
    }

    #[test]
    fn compound_warps_agree_on_geometry_and_shared_references() {
        use analyzer_core::presentation::PictureId;
        let (mut p, mut reads) = footprint(scaled(32));
        for i in [27, 28, 35, 36] {
            reads[i].role = ReadRole::Fir([64, 64]);
        }
        p.interpolated <<= Av2SamplePrediction::COMPOUND_BITS;
        let leg = |ref_list, prediction| Contribution {
            operation: Operation::Av2CompoundAffine {
                wedge_mask: None,
                ref_list,
                prediction,
                fractional_bits: Av2SamplePrediction::COMPOUND_BITS,
            },
            reference: PictureId(1),
            reads: reads.clone(),
        };
        let blend = |a, b| {
            Av2SamplePrediction::compound_blend(&[a, b], (8, 0), [8; 2], 8, 12, None).is_some()
        };
        assert!(blend(leg(0, p), leg(1, p)));
        let mut other = p;
        other.interpolated += 1;
        assert!(!blend(leg(0, p), leg(1, other)));
        let mut forged = leg(1, p);
        forged.reads[0].value += 1;
        assert!(!blend(leg(0, p), forged));
        other = p;
        other.ref_idx = 1;
        assert!(blend(leg(0, p), leg(1, other)));
        other.reference_size[0] -= 1;
        assert!(!blend(leg(0, p), leg(1, other)));
        other.slot = 1;
        other.source_unit = SubUnitId(2);
        other.current_size[1] -= 1;
        assert!(!blend(leg(0, p), leg(1, other)));
        other.current_size = p.current_size;
        other.source = Av2AffineSource::Local;
        assert!(!blend(leg(0, p), leg(1, other)));
        p.source = Av2AffineSource::Local;
        assert!(!blend(leg(0, p), leg(1, p)));
        assert!(blend(leg(0, p), leg(1, other)));
    }

    #[test]
    fn affine_wedge_needs_both_masks_and_accumulates_before_rounding() {
        use analyzer_core::presentation::PictureId;
        let mask = |weight| Av2WedgeMask {
            index: 38,
            inverted: true,
            weight,
            denominator: Av2WedgeMask::DENOMINATOR,
        };
        let leg = |ref_list: u8, wedge_mask| {
            let (mut p, reads) = footprint(scaled(32));
            p.source = Av2AffineSource::Local;
            p.ref_idx = ref_list;
            p.slot = ref_list;
            p.source_unit = SubUnitId(1 + u32::from(ref_list));
            p.interpolated = [2467, 2472][usize::from(ref_list)];
            Contribution {
                operation: Operation::Av2CompoundAffine {
                    wedge_mask,
                    ref_list,
                    prediction: p,
                    fractional_bits: Av2SamplePrediction::COMPOUND_BITS,
                },
                reference: PictureId(1 + u32::from(ref_list)),
                reads,
            }
        };
        let blend = |a, b, value| {
            Av2SamplePrediction::compound_blend(
                &[leg(0, a), leg(1, b)],
                (8, 0),
                [8; 2],
                8,
                value,
                None,
            )
        };
        let (a, b) = (Some(mask(4)), Some(mask(60)));
        assert!(matches!(blend(a, b, 154), Some(Blend::WedgeMask)));
        assert!(blend(a, b, 155).is_none());
        assert!(matches!(
            blend(Some(mask(0)), Some(mask(64)), 155),
            Some(Blend::WedgeMask)
        ));
        assert!(matches!(
            blend(Some(mask(64)), Some(mask(0)), 154),
            Some(Blend::WedgeMask)
        ));
        assert!(blend(Some(mask(0)), Some(mask(64)), 154).is_none());
        assert!(blend(Some(mask(64)), Some(mask(0)), 155).is_none());
        let invalid = |w| {
            Some(Av2WedgeMask {
                index: 68,
                ..mask(w)
            })
        };
        assert!(blend(invalid(4), invalid(60), 154).is_none());
        assert!(blend(None, b, 154).is_none());
        assert!(blend(a, None, 154).is_none());
        for wrong in [
            mask(59),
            mask(u8::MAX),
            Av2WedgeMask {
                index: 39,
                ..mask(60)
            },
            Av2WedgeMask {
                inverted: false,
                ..mask(60)
            },
            Av2WedgeMask {
                denominator: 63,
                ..mask(60)
            },
        ] {
            assert!(blend(a, Some(wrong), 154).is_none());
        }
    }

    #[test]
    fn mixed_warp_cannot_change_a_shared_slots_scale() {
        use analyzer_core::presentation::PictureId;
        let (mut p, reads) = footprint(scaled(32));
        p.interpolated <<= Av2SamplePrediction::COMPOUND_BITS;
        let warp = Contribution {
            operation: Operation::Av2CompoundAffine {
                wedge_mask: None,
                ref_list: 0,
                prediction: p,
                fractional_bits: Av2SamplePrediction::COMPOUND_BITS,
            },
            reference: PictureId(1),
            reads,
        };
        let mixed = |scale, slot, reference_extent| {
            let t = Contribution {
                reference: PictureId(1 + u32::from(slot)),
                operation: Operation::Av2CompoundTranslation {
                    ref_list: 1,
                    scale,
                    weighting: None,
                    fractional_bits: Av2SamplePrediction::COMPOUND_BITS,
                    prediction: Av2SamplePrediction {
                        ref_idx: 1,
                        slot,
                        source_unit: if slot == 0 {
                            p.source_unit
                        } else {
                            SubUnitId(2)
                        },
                        delta: [0; 2],
                        denominator: 8,
                        component_denominators: None,
                        filter: None,
                        phase_16: [0; 2],
                        coefficient_denominator: 64,
                        interpolated: p.interpolated,
                        reference_extent,
                    },
                },
                reads: vec![],
            };
            Av2SamplePrediction::compound_blend(&[warp.clone(), t], (8, 0), [8; 2], 8, 12, None)
                .is_some()
        };
        let mut grid = Av2ScaledGrid {
            current_size: p.current_size,
            reference_size: p.reference_size,
            block_origin: [8, 0],
            block_size: [8; 2],
            start_1024: [3872, -224],
            step_1024: [512; 2],
        };
        assert!(mixed(Some(grid), 0, [8; 2]));
        assert!(!mixed(None, 0, [16; 2]));
        assert!(!mixed(None, 1, [8; 2]));
        assert!(mixed(None, 1, [16; 2]));
        grid.reference_size[0] -= 1;
        assert!(!mixed(Some(grid), 0, [8; 2]));
        grid.current_size[1] -= 1;
        assert!(!mixed(Some(grid), 1, [8; 2]));
    }
}
