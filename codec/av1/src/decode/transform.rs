//! Inverse transforms from AV1 §7.13. Only the top-left 32×32 can contain
//! coded frequencies. The output is in spatial order, including FLIPADST.

const ROW_SHIFT: [u8; 19] = [0, 1, 2, 2, 2, 0, 0, 1, 1, 1, 1, 1, 1, 1, 1, 2, 2, 2, 2];

#[derive(Clone, Copy)]
enum Axis {
    Dct,
    Sine,
    Flipped,
    Identity,
}

use Axis::{Dct, Flipped, Identity, Sine};

// Horizontal pass first, vertical pass second. The bitstream names the
// vertical basis first. One-dimensional types use a scaled identity.
const BASES: [(Axis, Axis); 16] = [
    (Dct, Dct),
    (Dct, Sine),
    (Sine, Dct),
    (Sine, Sine),
    (Dct, Flipped),
    (Flipped, Dct),
    (Flipped, Flipped),
    (Flipped, Sine),
    (Sine, Flipped),
    (Identity, Identity),
    (Identity, Dct),
    (Dct, Identity),
    (Identity, Sine),
    (Sine, Identity),
    (Identity, Flipped),
    (Flipped, Identity),
];

/// In-place, row-major. The caller expands the coded rectangle with zeros.
pub(super) fn inverse(data: &mut [i32], size: u8, kind: u8, lossless: bool, depth: u8) {
    let width = super::tiles::tx_width(size);
    let height = super::tiles::tx_height(size);
    debug_assert_eq!(data.len(), width * height);
    let (horizontal, vertical) = BASES[kind as usize];
    let row_shift = ROW_SHIFT[size as usize];
    let column_shift = if lossless { 0 } else { 4 };
    let row_limit = 1i64 << (depth + 7);
    let column_limit = 1i64 << (depth + 5).max(15);
    let rectangular = width.ilog2().abs_diff(height.ilog2()) == 1;
    let mut scratch = [0i64; 64];
    let row = &mut scratch[..width];
    for input in data.chunks_exact_mut(width).take(32) {
        if input.iter().all(|&v| v == 0) {
            continue;
        }
        for (to, &from) in row.iter_mut().zip(input.iter()) {
            let value = i64::from(from);
            *to = if rectangular {
                q12(value * 2896)
            } else {
                value
            };
        }
        if lossless {
            walsh(row, 2);
        } else {
            axis(row, horizontal, row_limit);
        }
        for (sample, &value) in input.iter_mut().zip(row.iter()) {
            *sample = shift(value, row_shift).clamp(-column_limit, column_limit - 1) as i32;
        }
    }
    let column = &mut scratch[..height];
    for x in 0..width {
        for (to, row) in column.iter_mut().zip(data.chunks_exact(width)) {
            *to = i64::from(row[x]);
        }
        if lossless {
            walsh(column, 0);
        } else {
            axis(column, vertical, column_limit);
        }
        for (row, &value) in data.chunks_exact_mut(width).zip(column.iter()) {
            row[x] = shift(value, column_shift) as i32;
        }
    }
}

fn shift(value: i64, bits: u8) -> i64 {
    (value + ((1i64 << bits) >> 1)) >> bits
}

fn q12(value: i64) -> i64 {
    (value + 2048) >> 12
}

fn walsh(values: &mut [i64], shift: u8) {
    let a = values[0] >> shift;
    let c = values[1] >> shift;
    let d = values[2] >> shift;
    let b = values[3] >> shift;
    let sum = a + c;
    let diff = d - b;
    let middle = (sum - diff) >> 1;
    let l = middle - b;
    let r = middle - c;
    values.copy_from_slice(&[sum - l, l, r, diff + r]);
}

fn axis(line: &mut [i64], basis: Axis, limit: i64) {
    match basis {
        Dct => {
            for i in 0..line.len() {
                let next = reverse(i, line.len());
                if i < next {
                    line.swap(i, next);
                }
            }
            cosine_branch(line, limit);
        }
        Sine | Flipped => {
            sine(line, limit);
            if matches!(basis, Flipped) {
                line.reverse();
            }
        }
        Identity => {
            let scale = match line.len() {
                4 => 5793,
                8 => 8192,
                16 => 11586,
                32 => 16384,
                _ => unreachable!("identity is limited to 32 samples"),
            };
            for value in line {
                *value = q12(*value * scale);
            }
        }
    }
}

fn reverse(i: usize, len: usize) -> usize {
    if len == 1 {
        0
    } else {
        i.reverse_bits() >> (usize::BITS - len.ilog2())
    }
}

fn cosine(angle: usize) -> i64 {
    // round(4096 cos(kπ/128)) in the first quadrant, AV1 §7.13.2.1.
    const COS: [i64; 65] = [
        4096, 4095, 4091, 4085, 4076, 4065, 4052, 4036, 4017, 3996, 3973, 3948, 3920, 3889, 3857,
        3822, 3784, 3745, 3703, 3659, 3612, 3564, 3513, 3461, 3406, 3349, 3290, 3229, 3166, 3102,
        3035, 2967, 2896, 2824, 2751, 2675, 2598, 2520, 2440, 2359, 2276, 2191, 2106, 2019, 1931,
        1842, 1751, 1660, 1567, 1474, 1380, 1285, 1189, 1092, 995, 897, 799, 700, 601, 501, 401,
        301, 201, 101, 0,
    ];
    if angle > 64 {
        -COS[128 - angle]
    } else {
        COS[angle]
    }
}

fn rotate(line: &mut [i64], a: usize, b: usize, angle: usize, swap: bool) {
    let c = cosine(angle);
    let s = cosine(angle.abs_diff(64));
    let x = q12(line[a] * c - line[b] * s);
    let y = q12(line[a] * s + line[b] * c);
    (line[a], line[b]) = if swap { (y, x) } else { (x, y) };
}

fn butterfly(line: &mut [i64], a: usize, b: usize, limit: i64) {
    let sum = line[a] + line[b];
    let diff = line[a] - line[b];
    line[a] = sum.clamp(-limit, limit - 1);
    line[b] = diff.clamp(-limit, limit - 1);
}

fn fold(line: &mut [i64], reversed: bool, limit: i64) {
    for a in 0..line.len() / 2 {
        let b = line.len() - 1 - a;
        if reversed {
            butterfly(line, b, a, limit);
        } else {
            butterfly(line, a, b, limit);
        }
    }
}

// Each level works on the odd frequencies while the lower half is an
// independent, already permuted DCT. Within a level the butterfly span
// doubles until the two halves can be folded together.
fn cosine_branch(line: &mut [i64], limit: i64) {
    let n = line.len();
    if n == 2 {
        rotate(line, 0, 1, 32, true);
        return;
    }
    let (even, odd) = line.split_at_mut(n / 2);
    cosine_branch(even, limit);
    let half = odd.len();
    for i in 0..half / 2 {
        let angle = 64 - 64 / n - (256 / n) * reverse(i, half / 2);
        rotate(odd, i, half - 1 - i, angle, false);
    }
    let mut span = 2;
    while span < half {
        for (group, pairs) in odd.chunks_exact_mut(span).enumerate() {
            fold(pairs, group & 1 != 0, limit);
        }
        let count = half / (2 * span);
        if count == 1 {
            for i in span / 2..span {
                rotate(odd, half - 1 - i, i, 32, true);
            }
        } else {
            for group in 0..count / 2 {
                let base = 64 - 32 / count - (128 / count) * reverse(group, count / 2);
                let start = 2 * span * group + span / 2;
                for i in 0..span {
                    let angle = base + if i >= span / 2 { 64 } else { 0 };
                    let pos = start + i;
                    rotate(odd, half - 1 - pos, pos, angle, true);
                }
            }
        }
        span *= 2;
    }
    fold(line, false, limit);
}

fn sine(line: &mut [i64], limit: i64) {
    if let [a, b, c, d] = *line {
        let low = 1321 * a + 3803 * c + 2482 * d;
        let high = 2482 * a - 1321 * c - 3803 * d;
        let mid = 3344 * b;
        line.copy_from_slice(
            &[low + mid, high + mid, 3344 * (a - c + d), low + high - mid].map(q12),
        );
        return;
    }
    let n = line.len();
    let mut temp = [0; 16];
    let work = &mut temp[..n];
    for i in 0..n / 2 {
        work[2 * i] = line[n - 1 - 2 * i];
        work[2 * i + 1] = line[2 * i];
        rotate(work, 2 * i, 2 * i + 1, 64 - (4 * i + 1) * (32 / n), true);
    }
    let mut span = n / 2;
    while span >= 2 {
        for group in work.chunks_exact_mut(2 * span) {
            for i in 0..span {
                butterfly(group, i, i + span, limit);
            }
            let tail = &mut group[span..];
            match span {
                8 => {
                    rotate(tail, 0, 1, 56, true);
                    rotate(tail, 2, 3, 24, true);
                    rotate(tail, 5, 4, 8, true);
                    rotate(tail, 7, 6, 40, true);
                }
                4 => {
                    rotate(tail, 0, 1, 48, true);
                    rotate(tail, 3, 2, 16, true);
                }
                _ => rotate(tail, 0, 1, 32, true),
            }
        }
        span /= 2;
    }
    for (i, value) in line.iter_mut().enumerate() {
        let x = work[reverse(i ^ (i >> 1), n)];
        *value = if i & 1 == 0 { x } else { -x };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn horizontal_and_vertical_flips_use_different_axes() {
        let input = [
            8, -40, 14, -30, 33, 37, 0, 30, 44, -57, 15, -56, 9, 12, -63, -59,
        ];
        let mut horizontal = input;
        inverse(&mut horizontal, 0, 7, false, 8);
        assert_eq!(
            horizontal,
            [7, 1, 6, -4, 1, 1, -5, 8, -4, 0, 3, -3, 9, -5, -2, -5]
        );
        let mut vertical = input;
        inverse(&mut vertical, 0, 8, false, 8);
        horizontal.reverse();
        assert_eq!(horizontal, vertical);
    }

    #[test]
    fn coded_upper_left_region_drives_all_64_columns() {
        let mut data = [0; 64 * 16];
        data[0] = 1024;
        inverse(&mut data, 18, 0, false, 10);
        assert_eq!(data, [8; 64 * 16]);
    }

    #[test]
    fn lossless_is_reversible_on_negative_coefficients() {
        let mut data = [
            -37, -29, -26, 30, -51, -64, -25, -1, 14, -26, 47, 30, -45, -55, 55, -12,
        ];
        inverse(&mut data, 0, 0, true, 8);
        assert_eq!(
            data,
            [-14, -24, 3, 3, -13, 4, 7, -13, -3, -3, -4, -2, 12, 4, 6, -4]
        );
    }
}
