//! Scaling-list resolution and integer inverse transforms (§§7.4.2.1,
//! 7.4.2.2, 8.5.6–8.5.13). The two one-dimensional passes run in the
//! specified order: the signed half/quarter shifts do not commute.

use super::{Dc, DecodeError::Invalid, PlaneSample, Precision, Result, Transform};
use crate::{
    pps::Pps,
    scaling_list::{ScalingListRaw, SeqScalingMatrix},
    sps::Sps,
};

// Tables 8-13/14, indexed by the logical scan position.
pub(super) const SCAN4: [u8; 16] = [0, 1, 4, 8, 5, 2, 3, 6, 9, 12, 13, 10, 7, 11, 14, 15];
#[rustfmt::skip]
const SCAN8: [u8; 64] = [
     0, 1, 8,16, 9, 2, 3,10,17,24,32,25,18,11, 4, 5,
    12,19,26,33,40,48,41,34,27,20,13, 6, 7,14,21,28,
    35,42,49,56,57,50,43,36,29,22,15,23,30,37,44,51,
    58,59,52,45,38,31,39,46,53,60,61,54,47,55,62,63,
];
const FIELD4: [u8; 16] = [0, 4, 1, 8, 12, 5, 9, 13, 2, 6, 10, 14, 3, 7, 11, 15];
const FIELD8: [u8; 64] = [
    0, 8, 16, 1, 9, 24, 32, 17, 2, 25, 40, 48, 56, 33, 10, 3, 18, 41, 49, 57, 26, 11, 4, 19, 34,
    42, 50, 58, 27, 12, 5, 20, 35, 43, 51, 59, 28, 13, 6, 21, 36, 44, 52, 60, 29, 14, 22, 37, 45,
    53, 61, 30, 7, 15, 38, 46, 54, 62, 23, 31, 39, 47, 55, 63,
];

// The scaling matrix always uses the zig-zag scan, even if coefficient
// levels are sent in field order (§8.5.7). Index the weights by position.
const fn inverse_scan<const N: usize>(scan: [u8; N]) -> [u8; N] {
    let mut inverse = [0; N];
    let mut i = 0;
    while i < N {
        inverse[scan[i] as usize] = i as u8;
        i += 1;
    }
    inverse
}

const WEIGHT4: [u8; 16] = inverse_scan(SCAN4);
const WEIGHT8: [u8; 64] = inverse_scan(SCAN8);

// Tables 7-3 and 7-4 in transmission order (not raster order).
#[rustfmt::skip]
const DEFAULT4: [[u8;16];2] = [
    [ 6,13,13,20,20,20,28,28,28,28,32,32,32,37,37,42],
    [10,14,14,20,20,20,24,24,24,24,27,27,27,30,30,34],
];
#[rustfmt::skip]
const DEFAULT8: [[u8;64];2] = [
    [ 6,10,10,13,11,13,16,16,16,16,18,18,18,18,18,23,
     23,23,23,23,23,25,25,25,25,25,25,25,27,27,27,27,
     27,27,27,27,29,29,29,29,29,29,29,31,31,31,31,31,
     31,33,33,33,33,33,36,36,36,36,38,38,38,40,40,42],
    [ 9,13,13,15,13,15,17,17,17,17,19,19,19,19,19,21,
     21,21,21,21,21,22,22,22,22,22,22,22,24,24,24,24,
     24,24,24,24,25,25,25,25,25,25,25,27,27,27,27,27,
     27,28,28,28,28,28,30,30,30,30,32,32,32,33,33,35],
];

pub(super) struct Scaling {
    small: [[u8; 16]; 6],
    large: [[u8; 64]; 6],
    pub bypass_zero: bool,
    pub precision: Precision,
}

fn resolve<const N: usize>(raw: &ScalingListRaw<N>, default: [u8; N]) -> [u8; N] {
    if raw.delta_scale[0] == Some(-8) {
        default
    } else {
        raw.scale.map(|x| x as u8)
    }
}

impl Scaling {
    pub fn new(sps: &Sps, pps: &Pps, precision: Precision, plane: Option<u8>) -> Self {
        let high = sps.profile_idc_related.as_ref();
        let seq = high.and_then(|x| x.seq_scaling_matrix.as_ref());
        let pic = pps
            .more_data
            .as_ref()
            .and_then(|x| x.pic_scaling_matrix.as_ref());
        let mut scaling = Self {
            precision,
            small: [[16; 16]; 6],
            large: [[16; 64]; 6],
            bypass_zero: high.is_some_and(|x| x.qpprime_y_zero_transform_bypass_flag),
        };
        // Table 7-2 rule B keeps the sequence Y lists but still propagates
        // an overridden picture Y list to absent Cb/Cr lists.
        if let Some(seq) = seq {
            scaling.apply(seq, false);
        }
        if let Some(pic) = pic {
            scaling.apply(pic, seq.is_some());
        }
        // §8.5.8. Select after applying both sets of fallback rules.
        // Independent planes use the monochrome transform paths below.
        if let Some(c) = plane.map(usize::from) {
            for inter in 0..2 {
                scaling.small[3 * inter] = scaling.small[3 * inter + c];
                scaling.large[inter] = scaling.large[2 * c + inter];
            }
        }
        scaling
    }

    fn apply(&mut self, matrix: &SeqScalingMatrix, rule_b: bool) {
        let present = &matrix.seq_scaling_list_present_flag;
        for (i, raw) in matrix.scaling_list_4x4.iter().enumerate() {
            let default = DEFAULT4[i / 3];
            self.small[i] = if present[i] {
                resolve(raw, default)
            } else if i % 3 != 0 {
                self.small[i - 1]
            } else if rule_b {
                self.small[i]
            } else {
                default
            };
        }
        // 8×8 lists alternate intra and inter for each component.
        for (i, raw) in matrix.scaling_list_8x8.iter().enumerate() {
            let default = DEFAULT8[i % 2];
            self.large[i] = if present[6 + i] {
                resolve(raw, default)
            } else if i >= 2 {
                self.large[i - 2]
            } else if rule_b {
                self.large[i]
            } else {
                default
            };
        }
    }
}

pub(super) fn component_qp(y: i8, pps: &Pps, precision: Precision) -> [i8; 3] {
    // Table 8-15 after clipping qPI.
    const HIGH: [i8; 22] = [
        29, 30, 31, 32, 32, 33, 34, 34, 35, 35, 36, 36, 37, 37, 37, 38, 38, 38, 39, 39, 39, 39,
    ];
    let cb = i64::from(pps.chroma_qp_index_offset);
    let cr = pps
        .more_data
        .as_ref()
        .map_or(cb, |x| x.second_chroma_qp_index_offset);
    let qp = |offset: i64| {
        let index = offset
            .saturating_add(i64::from(y))
            .clamp(-i64::from(precision.qp_offset()), 51) as i8;
        if index < 30 {
            index
        } else {
            HIGH[(index - 30) as usize]
        }
    };
    [y, qp(cb), qp(cr)]
}

pub(super) struct Quant<'a> {
    pub scaling: &'a Scaling,
    pub qp: u8,
    pub component: usize,
    pub intra: bool,
    pub bypass: bool,
    pub field: bool,
}

impl Quant<'_> {
    fn factor(&self, large: bool, raster: usize) -> i32 {
        // Equations 8-313..318. The weight is in scan order but the
        // normalization class is a function of the raster coordinates.
        const N4: [[i32; 3]; 6] = [
            [10, 16, 13],
            [11, 18, 14],
            [13, 20, 16],
            [14, 23, 18],
            [16, 25, 20],
            [18, 29, 23],
        ];
        const N8: [[i32; 6]; 6] = [
            [20, 18, 32, 19, 25, 24],
            [22, 19, 35, 21, 28, 26],
            [26, 23, 42, 24, 33, 31],
            [28, 25, 45, 26, 35, 33],
            [32, 28, 51, 30, 40, 38],
            [36, 32, 58, 34, 46, 43],
        ];
        let m = usize::from(self.qp % 6);
        let inter = usize::from(!self.intra);
        if large {
            let class = match ((raster / 8) & 3, raster & 3) {
                (0, 0) => 0,
                (1 | 3, 1 | 3) => 1,
                (2, 2) => 2,
                (0, 1 | 3) | (1 | 3, 0) => 3,
                (0, 2) | (2, 0) => 4,
                _ => 5,
            };
            i32::from(self.scaling.large[2 * self.component + inter][usize::from(WEIGHT8[raster])])
                * N8[m][class]
        } else {
            let class = match ((raster / 4) & 1, raster & 1) {
                (0, 0) => 0,
                (1, 1) => 1,
                _ => 2,
            };
            i32::from(self.scaling.small[3 * inter + self.component][usize::from(WEIGHT4[raster])])
                * N4[m][class]
        }
    }

    fn scaled(&self, raw: i32, factor: i32, shift: u32, round: bool) -> Result<i32> {
        let product = i64::from(raw) * i64::from(factor);
        let bias = if round { 1 << (shift - 1) } else { 0 };
        let level = ((product << (self.qp / 6)) + bias) >> shift;
        let level = i32::try_from(level).map_err(|_| Invalid("scaled transform coefficient"))?;
        self.scaling.precision.check_level(level)
    }

    /// Produce one inverse-transform input per 4×4 block in raster order.
    pub fn dc(
        &self,
        list: &[i32],
        capture: Option<&mut PlaneSample>,
        selected: usize,
    ) -> Result<[i32; 16]> {
        let mut output = [0; 16];
        let scan: &[u8] = match list.len() {
            4 => &[0, 1, 2, 3],
            8 => &[0, 2, 1, 4, 6, 3, 5, 7],
            _ if self.field => &FIELD4,
            _ => &SCAN4,
        };
        for (&value, &slot) in list.iter().zip(scan) {
            output[usize::from(slot)] = value;
        }
        let levels = capture.as_ref().map(|_| output[..scan.len()].to_vec());
        if !self.bypass {
            match scan.len() {
                4 => separable(&mut output, |[x, y]| [x + y, x - y]),
                8 => {
                    // Equation 8-325. Two samples per row, four per column.
                    for row in output[..8].as_chunks_mut::<2>().0 {
                        let [a, b] = *row;
                        *row = [a + b, a - b];
                    }
                    for x in 0..2 {
                        let column = std::array::from_fn(|y| output[2 * y + x]);
                        for (y, v) in hadamard4(column).into_iter().enumerate() {
                            output[2 * y + x] = v;
                        }
                    }
                }
                _ => separable(&mut output, hadamard4),
            }
        }
        let hadamard = capture
            .as_ref()
            .filter(|_| !self.bypass)
            .map(|_| output[..scan.len()].to_vec());
        if !self.bypass {
            // 4:2:2 uses QP_DC = QP + 3 for the separate DC group.
            let dc = Quant {
                qp: self.qp + if scan.len() == 8 { 3 } else { 0 },
                ..*self
            };
            let factor = dc.factor(false, 0);
            let round = scan.len() != 4;
            for value in &mut output[..scan.len()] {
                self.scaling.precision.check_level(*value)?;
                *value = dc.scaled(*value, factor, if round { 6 } else { 5 }, round)?;
            }
        }
        if let (Some(sample), Some(levels)) = (capture, levels) {
            sample.dc = Some(Dc {
                columns: if scan.len() == 16 { 4 } else { 2 },
                scan_to_raster: scan.to_vec(),
                levels,
                hadamard: hadamard.unwrap_or_default(),
                scaled: if self.bypass {
                    Vec::new()
                } else {
                    output[..scan.len()].to_vec()
                },
                selected,
            });
        }
        Ok(output)
    }

    /// Inverse scan, scale and transform a 4×4 or 8×8 coefficient list.
    /// Separate DC has already been transformed and scaled by dc().
    pub fn block(
        &self,
        list: &[i32],
        dc: Option<i32>,
        interleaved: bool,
        capture: Option<&mut PlaneSample>,
    ) -> Result<[i32; 64]> {
        let large = list.len() == 64;
        let scan: &[u8] = match (large, self.field) {
            (true, true) => &FIELD8,
            (true, false) => &SCAN8,
            (false, true) => &FIELD4,
            (false, false) => &SCAN4,
        };
        let mut data = [0; 64];
        let mut levels = capture.as_ref().map(|_| vec![0; scan.len()]);
        for (i, &level) in list.iter().enumerate() {
            let index = usize::from(scan[i]);
            if let Some(levels) = &mut levels {
                levels[index] = level;
            }
            if level != 0 {
                data[index] = if self.bypass {
                    level
                } else {
                    self.scaled(
                        level,
                        self.factor(large, index),
                        if large { 6 } else { 4 },
                        true,
                    )?
                };
            }
        }
        if let Some(dc) = dc {
            data[0] = dc;
        }
        if let (Some(sample), Some(levels)) = (capture, levels) {
            let scan_to_raster = if interleaved {
                (0..64).map(|i| scan[(i % 16) * 4 + i / 16]).collect()
            } else {
                scan[usize::from(dc.is_some())..].to_vec()
            };
            sample.transform = Some(Transform {
                qp: self.qp,
                bypass: self.bypass,
                interleaved,
                scan_to_raster,
                levels,
                dequantized: (!self.bypass).then(|| data[..scan.len()].to_vec()),
                before_dpcm: None,
            });
        }
        if !self.bypass {
            if large {
                separable(&mut data, inverse8);
            } else {
                separable(&mut data, inverse4);
            }
            for x in &mut data[..scan.len()] {
                *x = (*x + 32) >> 6;
            }
        }
        Ok(data)
    }
}

fn separable<const N: usize>(matrix: &mut [i32], pass: fn([i32; N]) -> [i32; N]) {
    for i in 0..N {
        let row = std::array::from_fn(|j| matrix[i * N + j]);
        matrix[i * N..(i + 1) * N].copy_from_slice(&pass(row));
    }
    for j in 0..N {
        let col = std::array::from_fn(|i| matrix[i * N + j]);
        for (i, value) in pass(col).into_iter().enumerate() {
            matrix[i * N + j] = value;
        }
    }
}

fn hadamard4([a, b, c, d]: [i32; 4]) -> [i32; 4] {
    [a + b + c + d, a + b - c - d, a - b - c + d, a - b + c - d]
}

fn inverse4([a, b, c, d]: [i32; 4]) -> [i32; 4] {
    let u = a + c;
    let v = a - c;
    let w = (b >> 1) - d;
    let z = b + (d >> 1);
    [u + z, v + w, v - w, u - z]
}

fn inverse8([a, b, c, d, e, f, g, h]: [i32; 8]) -> [i32; 8] {
    let even = inverse4([a, c, e, g]);
    let p = f - d - h - (h >> 1);
    let q = b + h - d - (d >> 1);
    let r = h - b + f + (f >> 1);
    let s = d + f + b + (b >> 1);
    let odd = [s - (p >> 2), (q >> 2) - r, q + (r >> 2), p + (s >> 2)];
    std::array::from_fn(|i| {
        if i < 4 {
            even[i] + odd[i]
        } else {
            even[7 - i] - odd[7 - i]
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high444_scales_each_component_and_propagates_only_within_prediction_class() {
        let mut scaling = Scaling {
            small: [[16; 16]; 6],
            large: [[16; 64]; 6],
            bypass_zero: false,
            precision: Precision::default(),
        };
        let mut matrix = SeqScalingMatrix {
            seq_scaling_list_present_flag: [false; 12],
            scaling_list_4x4: [ScalingListRaw::default(); 6],
            scaling_list_8x8: [ScalingListRaw::default(); 6],
        };
        for (i, weight) in [11, 12, 13, 14, 15, 16].into_iter().enumerate() {
            matrix.seq_scaling_list_present_flag[6 + i] = true;
            matrix.scaling_list_8x8[i].scale.fill(weight);
        }
        scaling.apply(&matrix, false);
        let scales = |s: &Scaling| {
            std::array::from_fn::<_, 6, _>(|i| {
                Quant {
                    scaling: s,
                    qp: 0,
                    component: i / 2,
                    intra: i % 2 == 0,
                    bypass: false,
                    field: false,
                }
                .factor(true, 0)
            })
        };
        assert_eq!(scales(&scaling), [220, 240, 260, 280, 300, 320]);

        matrix.seq_scaling_list_present_flag.fill(false);
        matrix.seq_scaling_list_present_flag[8] = true;
        matrix.scaling_list_8x8[2].scale.fill(17);
        scaling.apply(&matrix, true);
        assert_eq!(scales(&scaling), [220, 240, 340, 240, 340, 240]);
    }
}
