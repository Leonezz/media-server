//! Validate the projected AV2 geometry without reproducing the decoder's
//! filter tables. Only the backend chooses the actual per-block filter.
use super::{Point, ReadRole, SampleRead, SubUnitId};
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

/// A single-reference prediction independently checked against reconstruction.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct Av2Fractional {
    pub ref_idx: u8,
    pub slot: u8,
    pub source_unit: SubUnitId,
    /// Signed eighths of a luma sample, including on the chroma planes.
    pub delta: [i32; 2],
    pub denominator: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub component_denominators: Option<[u8; 2]>,
    pub filter: Av2Filter,
    /// Non-negative sixteenths of a sample on this plane.
    pub phase_16: [u8; 2],
    /// Scale of each signed FIR axis.
    pub coefficient_denominator: u8,
    pub interpolated: u16,
    /// Reference plane extent used for extension, before visible cropping.
    pub reference_extent: [u32; 2],
}

impl Av2Fractional {
    pub const COEFFICIENT_DENOMINATOR: u8 = 64;

    pub(super) fn matches(
        &self,
        coded: Point,
        axes: [u8; 2],
        bit_depth: u8,
        reads: &[SampleRead],
    ) -> bool {
        if self.phase_16 == [0, 0] || self.coefficient_denominator != Self::COEFFICIENT_DENOMINATOR
        {
            return false;
        }
        let span = if self.filter == Av2Filter::Bilinear {
            2
        } else {
            8
        };
        let [w, h] = self.phase_16.map(|p| if p == 0 { 1 } else { span });
        if reads.len() != w * h {
            return false;
        }
        let mut origin = [i64::from(coded.0), i64::from(coded.1)];
        for i in 0..2 {
            let units = i32::from(axes[i]);
            let phase = self.delta[i].rem_euclid(units) * 16 / units;
            if phase != i32::from(self.phase_16[i])
                || origin[i] >= i64::from(self.reference_extent[i])
            {
                return false;
            }
            origin[i] += i64::from(self.delta[i].div_euclid(units));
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
