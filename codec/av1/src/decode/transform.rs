//! The inverse transforms (section 7.13): DCT of 4 to 64 points, ADST of 4, 8 and 16, identity, and the
//! Walsh-Hadamard transform for lossless blocks, as butterflies exactly as the specification writes them, and the
//! 2D transform built from them.

use crate::decode::consts::*;
use crate::decode::tables::{COS128_LOOKUP, TRANSFORM_ROW_SHIFT, TX_HEIGHT_LOG2, TX_WIDTH_LOG2};

fn brev(num_bits: u32, x: usize) -> usize {
    let mut t = 0;
    for i in 0..num_bits {
        let bit = (x >> i) & 1;
        t += bit << (num_bits - 1 - i);
    }
    t
}

fn cos128(angle: i32) -> i64 {
    let a = (angle & 255) as usize;
    i64::from(match a {
        0..=64 => COS128_LOOKUP[a],
        65..=128 => -COS128_LOOKUP[128 - a],
        129..=192 => -COS128_LOOKUP[a - 128],
        _ => COS128_LOOKUP[256 - a],
    })
}

fn sin128(angle: i32) -> i64 {
    cos128(angle - 64)
}

#[inline]
fn r12(x: i64) -> i32 {
    ((x + (1 << 11)) >> 12) as i32
}

/// The 1D transforms' working array and clamping range.
struct T {
    t: [i32; 64],
    r: u32,
}

impl T {
    /// `B(a, b, angle, flip)`: a butterfly rotation.
    #[inline]
    fn b(&mut self, a: usize, b: usize, angle: i32, flip: bool) {
        let (ta, tb) = (i64::from(self.t[a]), i64::from(self.t[b]));
        let x = ta * cos128(angle) - tb * sin128(angle);
        let y = ta * sin128(angle) + tb * cos128(angle);
        self.t[a] = r12(x);
        self.t[b] = r12(y);
        if flip {
            self.t.swap(a, b);
        }
    }

    /// `H(a, b, flip)`: a Hadamard rotation, clamped to r bits.
    #[inline]
    fn h(&mut self, a: usize, b: usize, flip: bool) {
        let (a, b) = if flip { (b, a) } else { (a, b) };
        let (x, y) = (i64::from(self.t[a]), i64::from(self.t[b]));
        let lo = -(1i64 << (self.r - 1));
        let hi = (1i64 << (self.r - 1)) - 1;
        self.t[a] = (x + y).clamp(lo, hi) as i32;
        self.t[b] = (x - y).clamp(lo, hi) as i32;
    }

    fn dct(&mut self, n: u32) {
        let n0 = 1usize << n;
        let copy = self.t;
        for i in 0..n0 {
            self.t[i] = copy[brev(n, i)];
        }
        let b4 = |i: usize| brev(4, i) as i32;
        let b3 = |i: usize| brev(3, i) as i32;
        let b2 = |i: usize| brev(2, i) as i32;
        if n == 6 {
            for i in 0..16 {
                self.b(32 + i, 63 - i, 63 - 4 * b4(i), false);
            }
        }
        if n >= 5 {
            for i in 0..8 {
                self.b(16 + i, 31 - i, 6 + (b3(7 - i) << 3), false);
            }
        }
        if n == 6 {
            for i in 0..16 {
                self.h(32 + i * 2, 33 + i * 2, i & 1 == 1);
            }
        }
        if n >= 4 {
            for i in 0..4 {
                self.b(8 + i, 15 - i, 12 + (b2(3 - i) << 4), false);
            }
        }
        if n >= 5 {
            for i in 0..8 {
                self.h(16 + 2 * i, 17 + 2 * i, i & 1 == 1);
            }
        }
        if n == 6 {
            for i in 0..4 {
                for j in 0..2 {
                    self.b(
                        62 - i * 4 - j,
                        33 + i * 4 + j,
                        60 - 16 * b2(i) + 64 * j as i32,
                        true,
                    );
                }
            }
        }
        if n >= 3 {
            for i in 0..2 {
                self.b(4 + i, 7 - i, 56 - 32 * i as i32, false);
            }
        }
        if n >= 4 {
            for i in 0..4 {
                self.h(8 + 2 * i, 9 + 2 * i, i & 1 == 1);
            }
        }
        if n >= 5 {
            for i in 0..2 {
                for j in 0..2 {
                    self.b(
                        30 - 4 * i - j,
                        17 + 4 * i + j,
                        24 + ((j as i32) << 6) + ((1 - i as i32) << 5),
                        true,
                    );
                }
            }
        }
        if n == 6 {
            for i in 0..8 {
                for j in 0..2 {
                    self.h(32 + i * 4 + j, 35 + i * 4 - j, i & 1 == 1);
                }
            }
        }
        for i in 0..2 {
            self.b(2 * i, 2 * i + 1, 32 + 16 * i as i32, i == 0);
        }
        if n >= 3 {
            for i in 0..2 {
                self.h(4 + 2 * i, 5 + 2 * i, i == 1);
            }
        }
        if n >= 4 {
            for i in 0..2 {
                self.b(14 - i, 9 + i, 48 + 64 * i as i32, true);
            }
        }
        if n >= 5 {
            for i in 0..4 {
                for j in 0..2 {
                    self.h(16 + 4 * i + j, 19 + 4 * i - j, i & 1 == 1);
                }
            }
        }
        if n == 6 {
            for i in 0..2 {
                for j in 0..4 {
                    self.b(
                        61 - i * 8 - j,
                        34 + i * 8 + j,
                        56 - i as i32 * 32 + ((j >> 1) as i32) * 64,
                        true,
                    );
                }
            }
        }
        for i in 0..2 {
            self.h(i, 3 - i, false);
        }
        if n >= 3 {
            self.b(6, 5, 32, true);
        }
        if n >= 4 {
            for i in 0..2 {
                for j in 0..2 {
                    self.h(8 + 4 * i + j, 11 + 4 * i - j, i == 1);
                }
            }
        }
        if n >= 5 {
            for i in 0..4 {
                self.b(29 - i, 18 + i, 48 + ((i >> 1) as i32) * 64, true);
            }
        }
        if n == 6 {
            for i in 0..4 {
                for j in 0..4 {
                    self.h(32 + 8 * i + j, 39 + 8 * i - j, i & 1 == 1);
                }
            }
        }
        if n >= 3 {
            for i in 0..4 {
                self.h(i, 7 - i, false);
            }
        }
        if n >= 4 {
            for i in 0..2 {
                self.b(13 - i, 10 + i, 32, true);
            }
        }
        if n >= 5 {
            for i in 0..2 {
                for j in 0..4 {
                    self.h(16 + i * 8 + j, 23 + i * 8 - j, i == 1);
                }
            }
        }
        if n == 6 {
            for i in 0..8 {
                self.b(59 - i, 36 + i, if i < 4 { 48 } else { 112 }, true);
            }
        }
        if n >= 4 {
            for i in 0..8 {
                self.h(i, 15 - i, false);
            }
        }
        if n >= 5 {
            for i in 0..4 {
                self.b(27 - i, 20 + i, 32, true);
            }
        }
        if n == 6 {
            for i in 0..8 {
                self.h(32 + i, 47 - i, false);
                self.h(48 + i, 63 - i, true);
            }
        }
        if n >= 5 {
            for i in 0..16 {
                self.h(i, 31 - i, false);
            }
        }
        if n == 6 {
            for i in 0..8 {
                self.b(55 - i, 40 + i, 32, true);
            }
        }
        if n == 6 {
            for i in 0..32 {
                self.h(i, 63 - i, false);
            }
        }
    }

    fn adst_in_permute(&mut self, n: u32) {
        let n0 = 1usize << n;
        let copy = self.t;
        for i in 0..n0 {
            let idx = if i & 1 == 1 { i - 1 } else { n0 - i - 1 };
            self.t[i] = copy[idx];
        }
    }

    fn adst_out_permute(&mut self, n: u32) {
        let n0 = 1usize << n;
        let copy = self.t;
        for i in 0..n0 {
            let a = (i >> 3) & 1;
            let b = ((i >> 2) & 1) ^ ((i >> 3) & 1);
            let c = ((i >> 1) & 1) ^ ((i >> 2) & 1);
            let d = (i & 1) ^ ((i >> 1) & 1);
            let idx = ((d << 3) | (c << 2) | (b << 1) | a) >> (4 - n);
            self.t[i] = if i & 1 == 1 {
                copy[idx].wrapping_neg()
            } else {
                copy[idx]
            };
        }
    }

    fn adst4(&mut self) {
        const SINPI_1_9: i64 = 1321;
        const SINPI_2_9: i64 = 2482;
        const SINPI_3_9: i64 = 3344;
        const SINPI_4_9: i64 = 3803;
        let t: [i64; 4] = std::array::from_fn(|i| i64::from(self.t[i]));
        let mut s = [0i64; 7];
        s[0] = SINPI_1_9 * t[0];
        s[1] = SINPI_2_9 * t[0];
        s[2] = SINPI_3_9 * t[1];
        s[3] = SINPI_4_9 * t[2];
        s[4] = SINPI_1_9 * t[2];
        s[5] = SINPI_2_9 * t[3];
        s[6] = SINPI_4_9 * t[3];
        let a7 = t[0] - t[2];
        let b7 = a7 + t[3];
        s[0] += s[3];
        s[1] -= s[4];
        s[3] = s[2];
        s[2] = SINPI_3_9 * b7;
        s[0] += s[5];
        s[1] -= s[6];
        let x0 = s[0] + s[3];
        let x1 = s[1] + s[3];
        let x2 = s[2];
        let x3 = s[0] + s[1] - s[3];
        self.t[0] = r12(x0);
        self.t[1] = r12(x1);
        self.t[2] = r12(x2);
        self.t[3] = r12(x3);
    }

    fn adst8(&mut self) {
        self.adst_in_permute(3);
        for i in 0..4 {
            self.b(2 * i, 2 * i + 1, 60 - 16 * i as i32, true);
        }
        for i in 0..4 {
            self.h(i, 4 + i, false);
        }
        for i in 0..2 {
            self.b(4 + 3 * i, 5 + i, 48 - 32 * i as i32, true);
        }
        for i in 0..2 {
            for j in 0..2 {
                self.h(4 * j + i, 2 + 4 * j + i, false);
            }
        }
        for i in 0..2 {
            self.b(2 + 4 * i, 3 + 4 * i, 32, true);
        }
        self.adst_out_permute(3);
    }

    fn adst16(&mut self) {
        self.adst_in_permute(4);
        for i in 0..8 {
            self.b(2 * i, 2 * i + 1, 62 - 8 * i as i32, true);
        }
        for i in 0..8 {
            self.h(i, 8 + i, false);
        }
        for i in 0..2 {
            self.b(8 + 2 * i, 9 + 2 * i, 56 - 32 * i as i32, true);
            self.b(13 + 2 * i, 12 + 2 * i, 8 + 32 * i as i32, true);
        }
        for i in 0..4 {
            for j in 0..2 {
                self.h(8 * j + i, 4 + 8 * j + i, false);
            }
        }
        for i in 0..2 {
            for j in 0..2 {
                self.b(4 + 8 * j + 3 * i, 5 + 8 * j + i, 48 - 32 * i as i32, true);
            }
        }
        for i in 0..2 {
            for j in 0..4 {
                self.h(4 * j + i, 2 + 4 * j + i, false);
            }
        }
        for i in 0..4 {
            self.b(2 + 4 * i, 3 + 4 * i, 32, true);
        }
        self.adst_out_permute(4);
    }

    fn adst(&mut self, n: u32) {
        match n {
            2 => self.adst4(),
            3 => self.adst8(),
            _ => self.adst16(),
        }
    }

    fn identity(&mut self, n: u32) {
        for v in self.t.iter_mut().take(1 << n) {
            let x = i64::from(*v);
            *v = match n {
                2 => r12(x * 5793),
                3 => (x * 2) as i32,
                4 => r12(x * 11586),
                _ => (x * 4) as i32,
            };
        }
    }

    fn wht(&mut self, shift: u32) {
        let mut a = self.t[0] >> shift;
        let mut c = self.t[1] >> shift;
        let mut d = self.t[2] >> shift;
        let mut b = self.t[3] >> shift;
        a = a.wrapping_add(c);
        d = d.wrapping_sub(b);
        let e = a.wrapping_sub(d) >> 1;
        b = e.wrapping_sub(b);
        c = e.wrapping_sub(c);
        a = a.wrapping_sub(b);
        d = d.wrapping_add(c);
        self.t[0] = a;
        self.t[1] = b;
        self.t[2] = c;
        self.t[3] = d;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Dct,
    Adst,
    Identity,
}

/// The 1D transforms a 2D transform type uses: (rows, columns).
fn kinds(tx_type: u8) -> (Kind, Kind) {
    let row = match tx_type {
        DCT_DCT | ADST_DCT | FLIPADST_DCT | H_DCT => Kind::Dct,
        DCT_ADST | ADST_ADST | DCT_FLIPADST | FLIPADST_FLIPADST | ADST_FLIPADST | FLIPADST_ADST
        | H_ADST | H_FLIPADST => Kind::Adst,
        _ => Kind::Identity,
    };
    let col = match tx_type {
        DCT_DCT | DCT_ADST | DCT_FLIPADST | V_DCT => Kind::Dct,
        ADST_DCT | ADST_ADST | FLIPADST_DCT | FLIPADST_FLIPADST | ADST_FLIPADST | FLIPADST_ADST
        | V_ADST | V_FLIPADST => Kind::Adst,
        _ => Kind::Identity,
    };
    (row, col)
}

/// The 2D inverse transform (section 7.13.3) of `coeffs` (`Dequant`, w by h, rows and columns past 32 zero) into
/// `out` (`Residual`, w by h).
pub fn inverse_transform_2d(
    coeffs: &[i32],
    out: &mut [i32],
    tx_sz: u8,
    tx_type: u8,
    lossless: bool,
    bit_depth: u32,
) {
    let log2w = u32::from(TX_WIDTH_LOG2[usize::from(tx_sz)]);
    let log2h = u32::from(TX_HEIGHT_LOG2[usize::from(tx_sz)]);
    let w = 1usize << log2w;
    let h = 1usize << log2h;
    let row_shift = if lossless {
        0
    } else {
        u32::from(TRANSFORM_ROW_SHIFT[usize::from(tx_sz)])
    };
    let col_shift = if lossless { 0 } else { 4 };
    let row_clamp = bit_depth + 8;
    let col_clamp = (bit_depth + 6).max(16);
    let (row_kind, col_kind) = kinds(tx_type);
    let col_lo = -(1i32 << (col_clamp - 1));
    let col_hi = (1i32 << (col_clamp - 1)) - 1;
    let mut t = T {
        t: [0; 64],
        r: row_clamp,
    };
    for i in 0..h {
        let row = &mut out[i * w..(i + 1) * w];
        if i >= 32 || coeffs[i * w..i * w + w.min(32)].iter().all(|&c| c == 0) {
            row.fill(0);
            continue;
        }
        t.t = [0; 64];
        t.t[..w.min(32)].copy_from_slice(&coeffs[i * w..i * w + w.min(32)]);
        if log2w.abs_diff(log2h) == 1 {
            for v in t.t.iter_mut().take(w) {
                *v = r12(i64::from(*v) * 2896);
            }
        }
        if lossless {
            t.wht(2);
        } else {
            match row_kind {
                Kind::Dct => t.dct(log2w),
                Kind::Adst => t.adst(log2w),
                Kind::Identity => t.identity(log2w),
            }
        }
        for j in 0..w {
            row[j] = round2_64(i64::from(t.t[j]), row_shift)
                .clamp(i64::from(col_lo), i64::from(col_hi)) as i32;
        }
    }
    t.r = col_clamp;
    for j in 0..w {
        t.t = [0; 64];
        for i in 0..h {
            t.t[i] = out[i * w + j];
        }
        if lossless {
            t.wht(0);
        } else {
            match col_kind {
                Kind::Dct => t.dct(log2h),
                Kind::Adst => t.adst(log2h),
                Kind::Identity => t.identity(log2h),
            }
        }
        for i in 0..h {
            out[i * w + j] = round2_64(i64::from(t.t[i]), col_shift) as i32;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The DCT-II's inverse computed directly, scaled as AV1's (each 1D pass multiplies by sqrt(n/2)).
    fn direct_idct(input: &[f64]) -> Vec<f64> {
        let n = input.len();
        (0..n)
            .map(|x| {
                (0..n)
                    .map(|k| {
                        let ck = if k == 0 {
                            std::f64::consts::FRAC_1_SQRT_2
                        } else {
                            1.0
                        };
                        ck * input[k]
                            * ((std::f64::consts::PI * (2 * x + 1) as f64 * k as f64)
                                / (2 * n) as f64)
                                .cos()
                    })
                    .sum::<f64>()
            })
            .collect()
    }

    #[test]
    fn dct_matches_direct_computation() {
        for n in 2..=6u32 {
            let size = 1usize << n;
            let input: Vec<i32> = (0..size)
                .map(|i| ((i * 37 + 11) % 200) as i32 - 100)
                .collect();
            let mut t = T { t: [0; 64], r: 24 };
            t.t[..size].copy_from_slice(&input);
            t.dct(n);
            let want = direct_idct(&input.iter().map(|&v| f64::from(v)).collect::<Vec<_>>());
            for i in 0..size {
                assert!(
                    (f64::from(t.t[i]) - want[i]).abs() < 2.0 + size as f64 / 8.0,
                    "n {n}, {i}: {} vs {}",
                    t.t[i],
                    want[i]
                );
            }
        }
    }

    #[test]
    fn adst4_matches_direct_computation() {
        // AV1's 4-point ADST: out[i] = 2 * sqrt(2) / 3 * sum of in[j] * sin(pi * (i + 1) * (2j + 1) / 9)
        let input = [100, -40, 25, 7];
        let mut t = T { t: [0; 64], r: 24 };
        t.t[..4].copy_from_slice(&input);
        t.adst4();
        for i in 0..4 {
            let want: f64 = (0..4)
                .map(|j| {
                    f64::from(input[j])
                        * (std::f64::consts::PI * ((i + 1) * (2 * j + 1)) as f64 / 9.0).sin()
                        * 2.0
                        * std::f64::consts::SQRT_2
                        / 3.0
                })
                .sum();
            assert!(
                (f64::from(t.t[i]) - want).abs() < 1.5,
                "{i}: {} vs {want}",
                t.t[i]
            );
        }
    }

    #[test]
    fn walsh_hadamard_is_its_own_inverse_up_to_scale() {
        let mut t = T { t: [0; 64], r: 24 };
        t.t[..4].copy_from_slice(&[4, 0, 0, 0]);
        t.wht(0);
        // A DC of 4 spreads as (a - b) halves: 2, 2, 2, ... in the lossless transform's scale
        assert_eq!(&t.t[..4], &[2, 2, 2, 2]);
    }

    #[test]
    fn a_dc_coefficient_gives_a_flat_block() {
        // A lone DC coefficient through the 2D DCT gives the same value everywhere
        for tx in [TX_4X4, 1, TX_16X16, TX_32X32, TX_64X64, 5, 7, 13, 17] {
            let w = tx_width(tx);
            let h = tx_height(tx);
            let mut c = vec![0; w * h];
            c[0] = 1024;
            let mut out = vec![0; w * h];
            inverse_transform_2d(&c, &mut out, tx, DCT_DCT, false, 8);
            assert!(out.iter().all(|&v| v == out[0]), "tx {tx}");
            assert!(out[0] > 0);
        }
    }

    #[test]
    fn identity_scales_by_the_size() {
        let mut t = T { t: [0; 64], r: 24 };
        t.t[..8].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        t.identity(3);
        assert_eq!(&t.t[..8], &[2, 4, 6, 8, 10, 12, 14, 16]);
        t.t[..4].copy_from_slice(&[4096, 0, 0, 0]);
        t.identity(2);
        assert_eq!(t.t[0], 5793);
    }

    #[test]
    fn huge_coefficients_never_overflow() {
        let c = vec![i32::MAX; 64 * 64];
        let mut out = vec![0; 64 * 64];
        for tx in 0..19u8 {
            for ty in [DCT_DCT, ADST_ADST, IDTX, FLIPADST_DCT] {
                inverse_transform_2d(&c, &mut out, tx, ty, false, 10);
            }
            inverse_transform_2d(&c, &mut out, tx, DCT_DCT, true, 8);
        }
    }
}
