//! Validate the projected AV2 geometry without reproducing the decoder's
//! filter tables. Only the backend chooses the actual per-block filter.
use super::{Blend, Point, ReadRole, SampleRead, SubUnitId};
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
    Cwp(Av2Cwp),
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

    /// AV2 §7.13.3.14. Check that the reported pair is consistent with
    /// the verified output. The outer rounding intervals include clipping.
    pub(super) fn compound_blend(
        &self,
        other: &Self,
        weighting: [Option<Av2CompoundWeight>; 2],
        coded: Point,
        axes: [u8; 2],
        bit_depth: u8,
        value: u16,
    ) -> Option<Blend> {
        if !matches!(bit_depth, 8 | 10)
            || (self.ref_idx == other.ref_idx && self.slot != other.slot)
            || (self.slot == other.slot && self.source_unit != other.source_unit)
            || self.reference_extent != other.reference_extent
            || self.filter.zip(other.filter).is_some_and(|(x, y)| x != y)
        {
            return None;
        }
        use Av2CompoundWeight::{Cwp, ImplicitMask};
        let (blend, weights, denominator) = match weighting {
            [None, None] => (Blend::EqualAverage, [1, 1], 2),
            [Some(ImplicitMask(a)), Some(ImplicitMask(b))]
                if a.denominator == Av2ImplicitMask::DENOMINATOR
                    && b.denominator == Av2ImplicitMask::DENOMINATOR =>
            {
                // The border test uses the integer anchor before FIR
                // support and edge extension, even for a zero-weight input.
                let on_screen = |p: &Self| {
                    let start = p.start(coded, axes);
                    (0..2).all(|i| (0..i64::from(p.reference_extent[i])).contains(&start[i]))
                };
                let visible = [on_screen(self), on_screen(other)];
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
        let max = (1u16 << bit_depth) - 1;
        let unit = i64::from(denominator) << Self::COMPOUND_BITS;
        let half = unit / 2;
        let center = i64::from(value) * unit;
        let sum =
            i64::from(self.interpolated) * weights[0] + i64::from(other.interpolated) * weights[1];
        (value <= max
            && (value == 0 || sum >= center - half)
            && (value == max || sum < center + half))
            .then_some(blend)
    }

    pub(super) fn matches(
        &self,
        coded: Point,
        axes: [u8; 2],
        bit_depth: u8,
        reads: &[SampleRead],
    ) -> bool {
        let integer = self.phase_16 == [0, 0];
        if integer != self.filter.is_none()
            || self.coefficient_denominator != Self::COEFFICIENT_DENOMINATOR
        {
            return false;
        }
        let span = if self.filter == Some(Av2Filter::Bilinear) {
            2
        } else {
            8
        };
        let [w, h] = self.phase_16.map(|p| if p == 0 { 1 } else { span });
        if reads.len() != w * h {
            return false;
        }
        let mut origin = self.start(coded, axes);
        for i in 0..2 {
            let units = i32::from(axes[i]);
            let phase = self.delta[i].rem_euclid(units) * 16 / units;
            if phase != i32::from(self.phase_16[i])
                || [coded.0, coded.1][i] >= self.reference_extent[i]
            {
                return false;
            }
            if phase != 0 && span == 8 {
                origin[i] -= 3;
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
                return read.role == ReadRole::IntegerSample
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
                ReadRole::LoadedOnly if span == 8 => {}
                _ => return false,
            }
        }
        // The active support is the Cartesian product of nonzero weights.
        // Neither a missing input nor an invented causal edge is valid.
        weights
            .iter()
            .all(|axis| axis.iter().sum::<i16>() == i16::from(self.coefficient_denominator))
            && reads.iter().enumerate().all(|(i, read)| {
                (read.role == ReadRole::LoadedOnly)
                    == (weights[0][i % w] == 0 || weights[1][i / w] == 0)
            })
    }
}
