//! The inverse transforms (specification section 8.7): the DCT for 4 to 32 points and the ADST for 4 to 16, built
//! from butterfly rotations as the specification describes them, and the Walsh-Hadamard transform of lossless frames;
//! then the 2D transform of a block, added to its prediction (section 8.6.2).
//!
//! Products are worked in 64 bits and each result kept to 32, wrapping as libvpx's do, so a damaged stream gives
//! wrong samples but never an overflow.

use crate::decode::tables::COS64;

/// Transform types: the vertical (column) transform first, then the horizontal (row) one. The fourth, 3, is ADST
/// both ways.
pub const DCT_DCT: u8 = 0;
pub const ADST_DCT: u8 = 1;
pub const DCT_ADST: u8 = 2;

fn cos64(angle: i32) -> i64 {
    let a = (angle & 127) as usize;
    i64::from(match a {
        0..=32 => COS64[a],
        33..=64 => -COS64[64 - a],
        65..=96 => -COS64[a - 64],
        _ => COS64[128 - a],
    })
}

fn sin64(angle: i32) -> i64 {
    cos64(angle - 32)
}

#[inline]
fn round14(x: i64) -> i32 {
    ((x + (1 << 13)) >> 14) as i32
}

fn brev(bits: u32, x: usize) -> usize {
    x.reverse_bits() >> (usize::BITS - bits)
}

/// A butterfly rotation, flipped after if `flip` (`B`).
#[inline]
fn b(t: &mut [i32], a: usize, bb: usize, angle: i32, flip: bool) {
    let (ta, tb) = (i64::from(t[a]), i64::from(t[bb]));
    let (c, s) = (cos64(angle), sin64(angle));
    let x = round14(ta * c - tb * s);
    let y = round14(ta * s + tb * c);
    if flip {
        t[a] = y;
        t[bb] = x;
    } else {
        t[a] = x;
        t[bb] = y;
    }
}

/// A Hadamard rotation, with the indices flipped if `flip` (`H`).
#[inline]
fn h(t: &mut [i32], a: usize, bb: usize, flip: bool) {
    let (a, bb) = if flip { (bb, a) } else { (a, bb) };
    let (x, y) = (t[a], t[bb]);
    t[a] = x.wrapping_add(y);
    t[bb] = x.wrapping_sub(y);
}

/// The inverse DCT of `t`, 2^`n` points, in place, its input already in bit-reversed order (section 8.7.1.3).
fn idct_core(t: &mut [i32], n: u32) {
    let n0 = 1usize << n;
    let n1 = n0 >> 1;
    let n2 = n0 >> 2;
    let n3 = n0 >> 3;
    let nn = n as usize;
    if n == 2 {
        b(t, 0, 1, 16, true);
    } else {
        idct_core(t, n - 1);
    }
    for i in 0..n2 {
        b(t, n1 + i, n0 - 1 - i, 32 - brev(5, n1 + i) as i32, false);
    }
    if n >= 3 {
        for i in 0..n3 {
            for j in 0..2 {
                h(t, n1 + 4 * i + 2 * j, n1 + 1 + 4 * i + 2 * j, j == 1);
            }
        }
    }
    if n == 5 {
        for i in 0..2 {
            for j in 0..2 {
                b(
                    t,
                    n0 - nn + 3 - n2 * j - 4 * i,
                    n1 + nn - 4 + n2 * j + 4 * i,
                    28 - 16 * i as i32 + 56 * j as i32,
                    true,
                );
            }
        }
        for i in 0..2 {
            for j in 0..4 {
                h(t, n1 + n3 * j + i, n1 + n2 - 5 + n3 * j - i, j & 1 == 1);
            }
        }
    }
    if n >= 4 {
        for i in 0..=usize::from(n == 5) {
            for j in 0..2 {
                b(
                    t,
                    n0 - nn + 2 - i - n2 * j,
                    n1 + nn - 3 + i + n2 * j,
                    24 + 48 * j as i32,
                    true,
                );
            }
        }
        for i in 0..=(2 * nn - 7) {
            for j in 0..2 {
                h(t, n1 + n2 * j + i, n1 + n2 - 1 + n2 * j - i, j & 1 == 1);
            }
        }
    }
    if n >= 3 {
        for i in 0..n3 {
            b(t, n0 - n3 - 1 - i, n1 + n3 + i, 16, true);
        }
    }
    for i in 0..n1 {
        h(t, i, n0 - 1 - i, false);
    }
}

/// The inverse DCT of 2^`n` points (2 to 5), in place.
pub fn idct(t: &mut [i32], n: u32) {
    let n0 = 1usize << n;
    let mut copy = [0i32; 32];
    copy[..n0].copy_from_slice(&t[..n0]);
    for i in 0..n0 {
        t[i] = copy[brev(n, i)];
    }
    idct_core(t, n);
}

const SINPI_1_9: i64 = 5283;
const SINPI_2_9: i64 = 9929;
const SINPI_3_9: i64 = 13377;
const SINPI_4_9: i64 = 15212;

fn iadst4(t: &mut [i32]) {
    let x = [
        i64::from(t[0]),
        i64::from(t[1]),
        i64::from(t[2]),
        i64::from(t[3]),
    ];
    let s0 = SINPI_1_9 * x[0];
    let s1 = SINPI_2_9 * x[0];
    let s2 = SINPI_3_9 * x[1];
    let s3 = SINPI_4_9 * x[2];
    let s4 = SINPI_1_9 * x[2];
    let s5 = SINPI_2_9 * x[3];
    let s6 = SINPI_4_9 * x[3];
    let v = i64::from((x[0] - x[2] + x[3]) as i32);
    let s7 = SINPI_3_9 * v;
    let x0 = s0 + s3 + s5;
    let x1 = s1 - s4 - s6;
    let x2 = s7;
    let x3 = s2;
    t[0] = round14(x0 + x3);
    t[1] = round14(x1 + x3);
    t[2] = round14(x2);
    t[3] = round14(x0 + x1 - x3);
}

/// A rotation into the higher precision array `s` (`SB`).
#[inline]
fn sb(t: &[i32], s: &mut [i64], a: usize, bb: usize, angle: i32, flip: bool) {
    let (ta, tb) = (i64::from(t[a]), i64::from(t[bb]));
    let (c, si) = (cos64(angle), sin64(angle));
    let x = ta * c - tb * si;
    let y = ta * si + tb * c;
    if flip {
        s[a] = y;
        s[bb] = x;
    } else {
        s[a] = x;
        s[bb] = y;
    }
}

/// A Hadamard rotation from `s` back into `t`, rounded (`SH`).
#[inline]
fn shr(t: &mut [i32], s: &[i64], a: usize, bb: usize) {
    t[a] = round14(s[a].wrapping_add(s[bb]));
    t[bb] = round14(s[a].wrapping_sub(s[bb]));
}

fn adst_input_permutation(t: &mut [i32], n0: usize) {
    let mut copy = [0i32; 16];
    copy[..n0].copy_from_slice(&t[..n0]);
    for i in 0..n0 / 2 {
        t[2 * i] = copy[n0 - 1 - 2 * i];
        t[2 * i + 1] = copy[2 * i];
    }
}

fn adst_output_permutation(t: &mut [i32], n: u32) {
    let mut copy = [0i32; 16];
    copy[..1 << n].copy_from_slice(&t[..1 << n]);
    if n == 4 {
        for a in 0..2 {
            for bb in 0..2 {
                for c in 0..2 {
                    for d in 0..2 {
                        t[8 * a + 4 * bb + 2 * c + d] =
                            copy[8 * (d ^ c) + 4 * (c ^ bb) + 2 * (bb ^ a) + a];
                    }
                }
            }
        }
    } else {
        for a in 0..2 {
            for bb in 0..2 {
                for c in 0..2 {
                    t[4 * a + 2 * bb + c] = copy[4 * (c ^ bb) + 2 * (bb ^ a) + a];
                }
            }
        }
    }
}

fn iadst8(t: &mut [i32]) {
    let mut s = [0i64; 8];
    adst_input_permutation(t, 8);
    for i in 0..4 {
        sb(t, &mut s, 2 * i, 1 + 2 * i, 30 - 8 * i as i32, true);
    }
    for i in 0..4 {
        shr(t, &s, i, 4 + i);
    }
    for i in 0..2 {
        sb(t, &mut s, 4 + 3 * i, 5 + i, 24 - 16 * i as i32, true);
    }
    for i in 0..2 {
        shr(t, &s, 4 + i, 6 + i);
    }
    for i in 0..2 {
        h(t, i, 2 + i, false);
    }
    for i in 0..2 {
        b(t, 2 + 4 * i, 3 + 4 * i, 16, true);
    }
    adst_output_permutation(t, 3);
    for i in 0..4 {
        t[1 + 2 * i] = t[1 + 2 * i].wrapping_neg();
    }
}

fn iadst16(t: &mut [i32]) {
    let mut s = [0i64; 16];
    adst_input_permutation(t, 16);
    for i in 0..8 {
        sb(t, &mut s, 2 * i, 1 + 2 * i, 31 - 4 * i as i32, true);
    }
    for i in 0..8 {
        shr(t, &s, i, 8 + i);
    }
    for i in 0..4 {
        sb(t, &mut s, 8 + 2 * i, 9 + 2 * i, 28 - 16 * i as i32, true);
    }
    for i in 0..4 {
        shr(t, &s, 8 + i, 12 + i);
    }
    for i in 0..4 {
        h(t, i, 4 + i, false);
    }
    for i in 0..2 {
        for j in 0..2 {
            sb(
                t,
                &mut s,
                4 + 8 * i + 3 * j,
                5 + 8 * i + j,
                24 - 16 * j as i32,
                true,
            );
        }
    }
    for i in 0..2 {
        for j in 0..2 {
            shr(t, &s, 4 + 8 * j + i, 6 + 8 * j + i);
        }
    }
    for i in 0..2 {
        for j in 0..2 {
            h(t, 8 * j + i, 2 + 8 * j + i, false);
        }
    }
    for i in 0..2 {
        for j in 0..2 {
            b(
                t,
                2 + 4 * j + 8 * i,
                3 + 4 * j + 8 * i,
                48 + 64 * (i ^ j) as i32,
                false,
            );
        }
    }
    adst_output_permutation(t, 4);
    for i in 0..2 {
        for j in 0..2 {
            let k = 1 + 12 * j + 2 * i;
            t[k] = t[k].wrapping_neg();
        }
    }
}

/// The inverse ADST of 2^`n` points (2 to 4), in place.
pub fn iadst(t: &mut [i32], n: u32) {
    match n {
        2 => iadst4(t),
        3 => iadst8(t),
        _ => iadst16(t),
    }
}

/// The inverse Walsh-Hadamard transform of 4 points, its input shifted down by `shift` first.
pub fn iwht(t: &mut [i32], shift: u32) {
    let mut a = t[0] >> shift;
    let mut c = t[1] >> shift;
    let mut d = t[2] >> shift;
    let mut bb = t[3] >> shift;
    a = a.wrapping_add(c);
    d = d.wrapping_sub(bb);
    let e = a.wrapping_sub(d) >> 1;
    bb = e.wrapping_sub(bb);
    c = e.wrapping_sub(c);
    a = a.wrapping_sub(bb);
    d = d.wrapping_add(c);
    t[0] = a;
    t[1] = bb;
    t[2] = c;
    t[3] = d;
}

/// Inverse transforms a 2^`n` x 2^`n` block of dequantized coefficients (row after row, `coefs`, which is left
/// zeroed) and adds it to the samples at `dst` (`stride` apart), clipped to `bit_depth` bits.
#[cfg(test)]
pub fn reconstruct(
    coefs: &mut [i32],
    n: u32,
    tx_type: u8,
    lossless: bool,
    dst: &mut [u16],
    stride: usize,
    bit_depth: u8,
) {
    inverse_add(coefs, n, tx_type, lossless, (dst, stride, None), bit_depth);
}

pub fn inverse_add(
    coefs: &mut [i32],
    n: u32,
    tx_type: u8,
    lossless: bool,
    (dst, stride, mut observed): (
        &mut [u16],
        usize,
        Option<&mut [crate::decode::inspect::Cell]>,
    ),
    bit_depth: u8,
) {
    let n0 = 1usize << n;
    let mut t = [0i32; 32];
    // Rows
    for i in 0..n0 {
        let row = &mut coefs[i * n0..(i + 1) * n0];
        if row.iter().all(|&c| c == 0) {
            continue;
        }
        t[..n0].copy_from_slice(row);
        if lossless {
            iwht(&mut t, 2);
        } else if tx_type == DCT_DCT || tx_type == ADST_DCT {
            idct(&mut t, n);
        } else {
            iadst(&mut t, n);
        }
        row.copy_from_slice(&t[..n0]);
    }
    // Columns, added to the prediction
    let max = (1i64 << bit_depth) - 1;
    let shift = if lossless { 0 } else { (n + 2).min(6) };
    for j in 0..n0 {
        for i in 0..n0 {
            t[i] = coefs[i * n0 + j];
        }
        if lossless {
            iwht(&mut t, 0);
        } else if tx_type == DCT_DCT || tx_type == DCT_ADST {
            idct(&mut t, n);
        } else {
            iadst(&mut t, n);
        }
        for (i, &v) in t.iter().enumerate().take(n0) {
            let r = if shift == 0 {
                i64::from(v)
            } else {
                (i64::from(v) + (1 << (shift - 1))) >> shift
            };
            if let Some(p) = dst.get_mut(i * stride + j) {
                if let Some(cells) = observed.as_mut() {
                    cells[i * stride + j].residual = r as i32;
                }
                *p = (i64::from(*p) + r).clamp(0, max) as u16;
            }
        }
    }
    coefs[..n0 * n0].fill(0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::PI;

    /// The inverse DCT worked directly: x[k] = sum of X[i] * c(i) * cos((2k + 1) i pi / 2N), with VP9's scaling
    /// (the DC basis times 1/sqrt(2), everything times sqrt(2 / N) * sqrt(N / 2)).
    fn direct_idct(input: &[i32]) -> Vec<f64> {
        let n = input.len();
        (0..n)
            .map(|k| {
                input
                    .iter()
                    .enumerate()
                    .map(|(i, &x)| {
                        let c = if i == 0 { 1.0 / 2f64.sqrt() } else { 1.0 };
                        f64::from(x)
                            * c
                            * ((2 * k + 1) as f64 * i as f64 * PI / (2 * n) as f64).cos()
                    })
                    .sum::<f64>()
                    * (2.0f64).sqrt()
                    / 2f64.sqrt()
            })
            .collect()
    }

    /// VP9's ADST: x[k] = sum of X[i] * sin((2k + 1)(2i + 1) pi / 4N), scaled the same way; the 4-point one is
    /// a different sine transform, sin(pi (k + 1)(2i + 1) / 9) times 2 * sqrt(2) / 3.
    fn direct_iadst(input: &[i32]) -> Vec<f64> {
        let n = input.len();
        (0..n)
            .map(|k| {
                input
                    .iter()
                    .enumerate()
                    .map(|(i, &x)| {
                        if n == 4 {
                            f64::from(x)
                                * ((k + 1) as f64 * (2 * i + 1) as f64 * PI / 9.0).sin()
                                * (2.0 * 2f64.sqrt() / 3.0)
                        } else {
                            f64::from(x)
                                * ((2 * k + 1) as f64 * (2 * i + 1) as f64 * PI / (4 * n) as f64)
                                    .sin()
                        }
                    })
                    .sum::<f64>()
            })
            .collect()
    }

    fn noise(seed: &mut u32) -> i32 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 17;
        *seed ^= *seed << 5;
        (*seed >> 20) as i32 - 2048
    }

    #[test]
    fn the_dct_matches_direct_computation() {
        let mut seed = 99;
        for n in 2..=5 {
            for _ in 0..20 {
                let input: Vec<i32> = (0..1 << n).map(|_| noise(&mut seed)).collect();
                let mut t = input.clone();
                idct(&mut t, n);
                let want = direct_idct(&input);
                for (k, (&got, want)) in t.iter().zip(&want).enumerate() {
                    // Each butterfly rounds, so allow a little per stage
                    assert!(
                        (f64::from(got) - want).abs() <= 2.0 * f64::from(n),
                        "n {n} k {k}: {got} vs {want}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_adst_matches_direct_computation() {
        let mut seed = 7;
        for n in 2..=4 {
            for _ in 0..20 {
                let input: Vec<i32> = (0..1 << n).map(|_| noise(&mut seed)).collect();
                let mut t = input.clone();
                iadst(&mut t, n);
                let want = direct_iadst(&input);
                for (k, (&got, want)) in t.iter().zip(&want).enumerate() {
                    assert!(
                        (f64::from(got) - want).abs() <= 2.0 * f64::from(n),
                        "n {n} k {k}: {got} vs {want}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_dc_coefficient_spreads_evenly() {
        // DC 64 through the 2D 8x8 DCT: 64 * (11585 / 16384)^2 = 32, then rounded by 2^5: 1 everywhere
        let mut coefs = vec![0i32; 64];
        coefs[0] = 64;
        let mut dst = vec![100u16; 64];
        reconstruct(&mut coefs, 3, DCT_DCT, false, &mut dst, 8, 8);
        assert!(dst.iter().all(|&p| p == 101), "{dst:?}");
        assert!(coefs.iter().all(|&c| c == 0));
        // Sums clip to the bit depth
        let mut coefs = vec![0i32; 16];
        coefs[0] = -30000;
        let mut dst = vec![1000u16; 16];
        reconstruct(&mut coefs, 2, 3, false, &mut dst, 4, 10);
        assert!(dst.iter().all(|&p| p < 1000));
    }

    #[test]
    fn the_walsh_hadamard_transform_inverts_exactly() {
        // The forward WHT of a 4x4 block (libvpx's vp9_fwht4x4), then the inverse, gives the block back
        let block: Vec<i32> = (0..16).map(|i| (i * 37 % 23) - 11).collect();
        let fwd = |input: &[i32; 4]| -> [i32; 4] {
            let (mut a, mut b, mut c, mut d) = (input[0], input[1], input[2], input[3]);
            a += b;
            d -= c;
            let e = (a - d) >> 1;
            b = e - b;
            c = e - c;
            a -= c;
            d += b;
            [a, c, d, b]
        };
        let mut tmp = [[0i32; 4]; 4];
        for (i, row) in tmp.iter_mut().enumerate() {
            *row = fwd(&[block[i], block[4 + i], block[8 + i], block[12 + i]]);
        }
        let mut coefs = vec![0i32; 16];
        for i in 0..4 {
            let out = fwd(&[tmp[0][i], tmp[1][i], tmp[2][i], tmp[3][i]]);
            for j in 0..4 {
                coefs[i * 4 + j] = out[j] * 4;
            }
        }
        let mut dst = vec![128u16; 16];
        reconstruct(&mut coefs, 2, DCT_DCT, true, &mut dst, 4, 8);
        let got: Vec<i32> = dst.iter().map(|&p| i32::from(p) - 128).collect();
        assert_eq!(got, block);
    }

    #[test]
    fn huge_coefficients_wrap_without_panicking() {
        for n in 2..=5 {
            let mut coefs = vec![i32::MAX; 1 << (2 * n)];
            coefs[3] = i32::MIN;
            let mut dst = vec![0u16; 1 << (2 * n)];
            reconstruct(
                &mut coefs,
                n,
                if n < 5 { 3 } else { DCT_DCT },
                false,
                &mut dst,
                1 << n,
                12,
            );
            let mut coefs = vec![i32::MIN; 16];
            reconstruct(&mut coefs, 2, DCT_DCT, true, &mut dst, 4, 12);
        }
    }
}
