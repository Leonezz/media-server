//! T.81 A.3.3–4, inverse quantization and two separable 8-point passes.
//! The rows below are the effective Q13 weights of the accurate integer
//! transform. Mirroring an output changes only odd-frequency signs.
use crate::{Precision, QuantizationTable, tables::BLOCK_LEN};

pub(super) const SIDE: usize = 8;
const FRACTION_BITS: usize = 13;
const NORMALIZATION_BITS: usize = 3;
const BASIS: [[i64; SIDE]; SIDE / 2] = [
    [8192, 11363, 10703, 9633, 8192, 6437, 4433, 2260],
    [8192, 9633, 4433, -2259, -8192, -11362, -10704, -6436],
    [8192, 6437, -4433, -11362, -8192, 2261, 10704, 9633],
    [8192, 2260, -10703, -6436, 8192, 9633, -4433, -11363],
];

// T.81 Figure A.6. Tables and coded coefficients have matching zig-zag order.
pub(super) const RASTER: [usize; BLOCK_LEN] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

pub(super) type Block = [i16; BLOCK_LEN];

fn rounded(value: i64, shift: usize) -> i64 {
    (value + (1 << (shift - 1))) >> shift
}

fn pass(input: [i64; SIDE], shift: usize) -> [i64; SIDE] {
    if input[1..].iter().all(|&value| value == 0) {
        return [rounded(input[0] << FRACTION_BITS, shift); SIDE];
    }
    let mut result = [0; SIDE];
    for (x, row) in BASIS.iter().enumerate() {
        let mut even = 0;
        let mut odd = 0;
        for k in (0..SIDE).step_by(2) {
            even += input[k] * row[k];
            odd += input[k + 1] * row[k + 1];
        }
        result[x] = rounded(even + odd, shift);
        result[SIDE - x - 1] = rounded(even - odd, shift);
    }
    result
}

pub(super) fn reconstruct(
    coefficients: &Block,
    table: &QuantizationTable,
    precision: Precision,
) -> [[u16; SIDE]; SIDE] {
    let midpoint = 1i64 << (precision as u8 - 1);
    let sample = |value: i64| (value + midpoint).clamp(0, 2 * midpoint - 1) as u16;
    inverse(coefficients, table, precision).map(|row| row.map(sample))
}

pub(super) fn dequantize(level: i16, step: u16) -> i32 {
    i32::from(level) * i32::from(step)
}

/// Spatial residual before the level shift and sample-domain saturation.
pub(super) fn inverse(
    coefficients: &Block,
    table: &QuantizationTable,
    precision: Precision,
) -> [[i64; SIDE]; SIDE] {
    let retained = match precision {
        Precision::Eight => 2,
        Precision::Twelve => 1,
    };
    if coefficients[1..].iter().all(|&v| v == 0) {
        let dc = i64::from(dequantize(coefficients[0], table.values[0]));
        return [[rounded(dc, NORMALIZATION_BITS); SIDE]; SIDE];
    }
    // Signed 16-bit coefficients times unsigned 16-bit quantizers fit
    // below 2^31. Even the second unrounded Q13 sum fits in i64.
    let mut columns = [[0; SIDE]; SIDE];
    for (z, &i) in RASTER.iter().enumerate() {
        columns[i % SIDE][i / SIDE] = i64::from(dequantize(coefficients[z], table.values[z]));
    }
    let columns = columns.map(|column| pass(column, FRACTION_BITS - retained));
    std::array::from_fn(|y| {
        let row = std::array::from_fn(|x| columns[x][y]);
        pass(row, FRACTION_BITS + retained + NORMALIZATION_BITS)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::{PI, SQRT_2};

    #[test]
    fn each_fixed_point_basis_matches_the_analytic_transform() {
        for (x, row) in BASIS.iter().enumerate() {
            for (k, &weight) in row.iter().enumerate() {
                let scale = if k == 0 { 1.0 } else { SQRT_2 };
                let phase = ((2 * x + 1) * k) as f64 * PI / 16.0;
                let exact = scale * phase.cos() * (1 << FRACTION_BITS) as f64;
                assert!((weight as f64 - exact).abs() < 2.0, "{x} {k}");
            }
        }
        let mut order = RASTER;
        order.sort_unstable();
        assert_eq!(order, std::array::from_fn(|i| i));
    }
}
