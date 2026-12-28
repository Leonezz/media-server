//! Shared 8×8 DCT coordinates and separable real-number inverse transform.
//! Each codec supplies its own dequantization, mismatch rule, rounding
//! and clipping. Integer transforms with prescribed intermediate rounding
//! (for example JPEG's fixed-point path) share only the scan mapping.
use std::{
    f64::consts::{FRAC_1_SQRT_2, PI},
    sync::LazyLock,
};

pub const SIDE: usize = 8;
pub const AREA: usize = SIDE * SIDE;

/// From bitstream index to row-major coefficient position.
/// ITU-T T.81 Fig. A.6 and H.262 (2012) Fig. 7-2.
pub const ZIG_ZAG: [usize; AREA] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

/// Return unrounded spatial values in row-major order. The orthonormal
/// basis in ITU-T H.262 Annex A and SMPTE RDD 36 §7.4 is invariant
/// across blocks, sample depths and quantization matrices.
pub fn inverse(coefficients: [[f64; SIDE]; SIDE]) -> [[f64; SIDE]; SIDE] {
    static BASIS: LazyLock<[[f64; SIDE]; SIDE]> = LazyLock::new(|| {
        std::array::from_fn(|x| {
            std::array::from_fn(|u| {
                if u == 0 {
                    0.5 * FRAC_1_SQRT_2
                } else {
                    0.5 * ((2 * x + 1) as f64 * u as f64 * PI / 16.0).cos()
                }
            })
        })
    });
    let pass = |input: [[f64; SIDE]; SIDE]| {
        BASIS
            .map(|row| input.map(|line| row.into_iter().zip(line).map(|(c, v)| c * v).sum::<f64>()))
    };
    pass(pass(coefficients))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zig_zag_traverses_alternating_diagonals() {
        let mut order = ZIG_ZAG;
        order.sort_unstable();
        assert_eq!(order, std::array::from_fn(|i| i));
        for pair in ZIG_ZAG.windows(2) {
            let position = |i: usize| (i / SIDE, i % SIDE);
            let (y, x) = position(pair[0]);
            let (ny, nx) = position(pair[1]);
            if y + x == ny + nx {
                assert_eq!((ny.abs_diff(y), nx.abs_diff(x)), (1, 1));
                assert_eq!(ny > y, (x + y) % 2 == 1);
            } else {
                assert_eq!(ny + nx, y + x + 1);
                assert_eq!(ny.abs_diff(y) + nx.abs_diff(x), 1);
            }
        }
    }

    #[test]
    fn all_basis_functions_keep_fractional_precision_before_rounding() {
        for k in 0..64 {
            let mut block = [[0.; 8]; 8];
            let (v, u) = (k / 8, k % 8);
            block[v][u] = if k % 2 == 0 { 37.125 } else { -100.75 };
            let basis = |x: usize, f: usize| {
                if f == 0 {
                    1. / 2f64.sqrt()
                } else {
                    ((x as f64 + 0.5) * f as f64 * std::f64::consts::PI / 8.).cos()
                }
            };
            for (y, row) in inverse(block).iter().enumerate() {
                for (x, sample) in row.iter().enumerate() {
                    let expected = 0.25 * block[v][u] * basis(x, u) * basis(y, v);
                    assert!((sample - expected).abs() < 1e-11);
                }
            }
        }
    }
}
