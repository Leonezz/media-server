//! VP9 §8.7. Separable fixed-point inverse transforms. Each pass operates on
//! one line; precision is retained across the paired rotations of the ADST.

pub(super) fn inverse(
    coefficients: &mut [i32],
    tx_size: u8,
    tx_type: u8,
    lossless: bool,
    bit_depth: u8,
) {
    let side = 4usize << tx_size;
    debug_assert_eq!(coefficients.len(), side * side);
    debug_assert!(!lossless || side == 4);
    debug_assert!(side < 32 || tx_type == 0);
    // A conforming pass fits in signed (8 + bit_depth) bits. Bound the
    // intermediate buffer even for out-of-range transform input.
    let limit = 1i64 << (7 + bit_depth);
    let mut scratch = [0i64; 32];
    let line = &mut scratch[..side];
    for row in coefficients.chunks_exact_mut(side) {
        for (sample, &value) in line.iter_mut().zip(row.iter()) {
            *sample = i64::from(value);
        }
        if lossless {
            walsh(line, 2);
        } else {
            transform(line, tx_type & 2 != 0);
        }
        for (value, &sample) in row.iter_mut().zip(line.iter()) {
            *value = sample.clamp(-limit, limit - 1) as i32;
        }
    }
    let shift = (tx_size + 4).min(6);
    for x in 0..side {
        for (sample, row) in line.iter_mut().zip(coefficients.chunks_exact(side)) {
            *sample = i64::from(row[x]);
        }
        if lossless {
            walsh(line, 0);
        } else {
            transform(line, tx_type & 1 != 0);
        }
        for (row, &sample) in coefficients.chunks_exact_mut(side).zip(line.iter()) {
            let value = sample.clamp(-limit, limit - 1);
            row[x] = if lossless {
                value
            } else {
                (value + (1 << (shift - 1))) >> shift
            } as i32;
        }
    }
}

fn walsh(line: &mut [i64], shift: u8) {
    let a = line[0] >> shift;
    let c = line[1] >> shift;
    let d = line[2] >> shift;
    let b = line[3] >> shift;
    let sum = a + c;
    let diff = d - b;
    let mid = (sum - diff) >> 1;
    let left = mid - b;
    let right = mid - c;
    line.copy_from_slice(&[sum - left, left, right, diff + right]);
}

fn transform(line: &mut [i64], sine: bool) {
    if sine {
        adst(line);
    } else {
        let bits = line.len().ilog2();
        for index in 0..line.len() {
            let other = reversed(index, bits);
            if other > index {
                line.swap(index, other);
            }
        }
        dct_stage(line);
    }
}

fn reversed(value: usize, bits: u32) -> usize {
    value.reverse_bits() >> (usize::BITS - bits)
}

fn cosine(angle: i32) -> i64 {
    // round(2^14 cos(kπ/64)), first quadrant.
    const QUADRANT: [i64; 33] = [
        16384, 16364, 16305, 16207, 16069, 15893, 15679, 15426, 15137, 14811, 14449, 14053, 13623,
        13160, 12665, 12140, 11585, 11003, 10394, 9760, 9102, 8423, 7723, 7005, 6270, 5520, 4756,
        3981, 3196, 2404, 1606, 804, 0,
    ];
    let index = (angle & 127) as usize;
    let index = index.min(128 - index);
    if index > 32 {
        -QUADRANT[64 - index]
    } else {
        QUADRANT[index]
    }
}

fn round(value: i64) -> i64 {
    (value + 8192) >> 14
}

fn rotate(line: &mut [i64], a: usize, b: usize, angle: i32, flip: bool, delayed: bool) {
    let cos = cosine(angle);
    let sin = cosine(angle - 32);
    let x = line[a] * cos - line[b] * sin;
    let y = line[a] * sin + line[b] * cos;
    let (x, y) = if flip { (y, x) } else { (x, y) };
    line[a] = if delayed { x } else { round(x) };
    line[b] = if delayed { y } else { round(y) };
}

fn combine(line: &mut [i64], a: usize, b: usize, reverse: bool) {
    let (a, b) = if reverse { (b, a) } else { (a, b) };
    (line[a], line[b]) = (line[a] + line[b], line[a] - line[b]);
}

fn combine_scaled(line: &mut [i64], a: usize, b: usize) {
    combine(line, a, b, false);
    line[a] = round(line[a]);
    line[b] = round(line[b]);
}

// The even-frequency branch has already been permuted by the caller.
// Progressively merge odd-frequency pairs, then join the two branches.
fn dct_stage(line: &mut [i64]) {
    let n = line.len();
    let (half, quarter, eighth) = (n / 2, n / 4, n / 8);
    if n == 4 {
        rotate(line, 0, 1, 16, true, false);
    } else {
        dct_stage(&mut line[..half]);
    }
    for i in 0..quarter {
        let angle = 32 - reversed(half + i, 5) as i32;
        rotate(line, half + i, n - 1 - i, angle, false, false);
    }
    for group in line[half..].as_chunks_mut::<4>().0 {
        combine(group, 0, 1, false);
        combine(group, 2, 3, true);
    }
    if n == 32 {
        for (i, angle) in [28, 12, 84, 68].into_iter().enumerate() {
            rotate(line, 30 - 4 * i, 17 + 4 * i, angle, true, false);
        }
        for (j, group) in line[half..].as_chunks_mut::<4>().0.iter_mut().enumerate() {
            combine(group, 0, 3, j & 1 != 0);
            combine(group, 1, 2, j & 1 != 0);
        }
    }
    if n >= 16 {
        let inner = n.ilog2() as usize - 3;
        for (j, angle) in [24, 72].into_iter().enumerate() {
            for i in 0..n / 16 {
                let offset = inner + i + quarter * j;
                rotate(line, n - 1 - offset, half + offset, angle, true, false);
            }
        }
        for (j, group) in line[half..].chunks_exact_mut(quarter).enumerate() {
            for i in 0..eighth {
                combine(group, i, quarter - 1 - i, j == 1);
            }
        }
    }
    for i in 0..eighth {
        rotate(line, n - eighth - 1 - i, half + eighth + i, 16, true, false);
    }
    for i in 0..half {
        combine(line, i, n - 1 - i, false);
    }
}

fn adst(line: &mut [i64]) {
    if let [a, b, c, d] = *line {
        let left = 5283 * a + 15212 * c + 9929 * d;
        let right = 9929 * a - 5283 * c - 15212 * d;
        let centre = 13377 * b;
        line.copy_from_slice(
            &[
                left + centre,
                right + centre,
                13377 * (a - c + d),
                left + right - centre,
            ]
            .map(round),
        );
        return;
    }
    let n = line.len();
    let mut staged = [0; 16];
    let work = &mut staged[..n];
    for i in 0..n / 2 {
        work[2 * i] = line[n - 1 - 2 * i];
        work[2 * i + 1] = line[2 * i];
        let angle = 32 - ((4 * i + 1) * (16 / n)) as i32;
        rotate(work, 2 * i, 2 * i + 1, angle, true, true);
    }
    for i in 0..n / 2 {
        combine_scaled(work, i, n / 2 + i);
    }
    if n == 16 {
        for i in 0..4 {
            rotate(work, 8 + 2 * i, 9 + 2 * i, 28 - 16 * i as i32, true, true);
        }
        for i in 0..4 {
            combine_scaled(work, 8 + i, 12 + i);
            combine(work, i, 4 + i, false);
        }
    }
    for group in work.as_chunks_mut::<8>().0 {
        rotate(group, 4, 5, 24, true, true);
        rotate(group, 7, 6, 8, true, true);
        combine_scaled(group, 4, 6);
        combine_scaled(group, 5, 7);
        combine(group, 0, 2, false);
        combine(group, 1, 3, false);
    }
    for (i, group) in work.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        if n == 8 {
            rotate(group, 2, 3, 16, true, false);
        } else {
            let angle = if matches!(i, 1 | 2) { 112 } else { 48 };
            rotate(group, 2, 3, angle, false, false);
        }
    }
    for (i, value) in line.iter_mut().enumerate() {
        let sample = work[reversed(i ^ (i >> 1), n.ilog2())];
        let negate = if n == 8 {
            i & 1 != 0
        } else {
            matches!(i, 1 | 3 | 13 | 15)
        };
        *value = if negate { -sample } else { sample };
    }
}

#[cfg(test)]
mod tests {
    use super::inverse;

    #[test]
    fn dc_normalization_includes_the_two_dct_roundings() {
        for (size, expected) in [32, 16, 8, 8].into_iter().enumerate() {
            let mut dc = vec![0; 16 << (2 * size)];
            dc[0] = 1024;
            inverse(&mut dc, size as u8, 0, false, 10);
            assert!(dc.iter().all(|&sample| sample == expected));
        }
    }

    #[test]
    fn directional_and_lossless_vectors() {
        // Isolated 4×4 residuals, before adding prediction. Asymmetric inputs
        // distinguish the two mixed row/column paths and negative rounding.
        for (kind, lossless, mut coeffs, expected) in [
            (
                1,
                false,
                [
                    24, -58, 13, 36, -59, -56, 58, -52, -6, 41, 9, -47, 28, -27, -27, -40,
                ],
                [-4, 2, -8, 5, -2, -9, -2, 4, -4, -1, 7, 6, 5, 1, 6, -1],
            ),
            (
                2,
                false,
                [
                    27, 16, 40, -64, -3, -15, -54, 12, -51, -52, -24, -11, 47, -63, -63, -24,
                ],
                [-9, 1, 1, 2, 10, 4, -4, -1, 0, 7, 1, 8, 3, 1, -9, 2],
            ),
            (
                3,
                false,
                [
                    -37, -60, -16, -25, 44, -60, 48, -54, 42, 52, 31, -29, -63, -30, -35, -11,
                ],
                [-2, 3, -5, 7, -1, 0, -2, 10, -12, -9, -3, -3, 0, 1, 0, -4],
            ),
            (
                0,
                true,
                [
                    -37, -29, -26, 30, -51, -64, -25, -1, 14, -26, 47, 30, -45, -55, 55, -12,
                ],
                [-14, -24, 3, 3, -13, 4, 7, -13, -3, -3, -4, -2, 12, 4, 6, -4],
            ),
        ] {
            inverse(&mut coeffs, 0, kind, lossless, 8);
            assert_eq!(coeffs, expected);
        }
    }
}
