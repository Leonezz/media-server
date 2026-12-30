//! ISO/IEC 23003-3:2020 §7.12. Inverse algebraic vector quantization
//! shared by LPC refinement and forward aliasing cancellation.
use super::{AvqIndex, DIMENSION, LAST_BASE};

type Vector = [i32; DIMENSION];

impl AvqIndex {
    /// Eight signed coefficients in transmission order, before LPC
    /// weighting or FAC gain. Q36 can exceed the signed 16-bit range.
    pub fn coefficients(&self) -> [i32; DIMENSION] {
        let Some(index) = self.code_book_index else {
            return [0; DIMENSION];
        };
        let (bits, extension) = self.qn.widths();
        let book = if bits == u32::from(LAST_BASE) * 4 {
            &Q4[..]
        } else {
            &Q3[..]
        };
        let base = permute(book, usize::from(index));
        let Some(k) = self.kv else { return base };
        let scale = 1 << extension;
        let correction = voronoi(k, scale);
        std::array::from_fn(|i| scale * base[i] + correction[i])
    }
}

#[derive(Clone, Copy)]
struct Leader {
    values: [i8; DIMENSION],
    // Exclusive cumulative permutation count. The last Q4 entry ends at 65536.
    end: u32,
}

// Within a run of equal absolute values, positive signs precede negative
// ones. Zero has no sign. Only sums divisible by four occur in RE8.
// Enumerating in sign-code order yields the standard signed leaders and
// offsets without storing a second set of hand-maintained tables.
const fn leaders<const N: usize>(size: u32, absolute: &[[i8; DIMENSION]]) -> [Leader; N] {
    const FACT: [u32; 9] = [1, 1, 2, 6, 24, 120, 720, 5040, 40320];
    let mut out = [Leader {
        values: [0; DIMENSION],
        end: 0,
    }; N];
    let (mut count, mut end) = (0, 0);
    let mut i = 0;
    while i < absolute.len() {
        let mut mask = 0;
        'masks: while mask < (1 << DIMENSION) {
            let signs = mask;
            mask += 1;
            let mut values = absolute[i];
            let (mut sum, mut run, mut divisor) = (0, 1, 1);
            let mut j = 0;
            while j < DIMENSION {
                if signs & (1 << (DIMENSION - 1 - j)) != 0 {
                    if values[j] == 0 {
                        continue 'masks;
                    }
                    values[j] = -values[j];
                }
                if j != 0 {
                    if values[j - 1] == values[j] {
                        run += 1;
                    } else {
                        if values[j - 1] == -values[j] && values[j] > 0 {
                            continue 'masks;
                        }
                        divisor *= FACT[run];
                        run = 1;
                    }
                }
                sum += values[j] as i32;
                j += 1;
            }
            if sum % 4 == 0 {
                end += FACT[DIMENSION] / (divisor * FACT[run]);
                out[count] = Leader { values, end };
                count += 1;
            }
        }
        i += 1;
    }
    assert!(count == N && end == size);
    out
}

// A symbol with multiplicity w occupies w/n of the remaining ranks.
// Extract it without disturbing the order of the remaining alphabet.
fn permute(book: &[Leader], index: usize) -> Vector {
    let slot = book.partition_point(|entry| entry.end as usize <= index);
    let start = if slot == 0 {
        0
    } else {
        book[slot - 1].end as usize
    };
    let mut rank = index - start;
    let mut count = book[slot].end as usize - start;
    let mut values = book[slot].values;
    for pos in 0..DIMENSION {
        let mut i = pos;
        loop {
            let mut j = i + 1;
            while j < DIMENSION && values[i] == values[j] {
                j += 1;
            }
            let width = count * (j - i) / (DIMENSION - pos);
            if rank < width {
                values[pos..=i].rotate_right(1);
                count = width;
                break;
            }
            rank -= width;
            i = j;
        }
    }
    values.map(i32::from)
}

// Work in units of 1/m throughout. The largest generator coordinate is
// 17*(2^16-1). Squared distances, unlike coordinates, need 64 bits.
fn voronoi(k: [u16; DIMENSION], m: i32) -> Vector {
    let k = k.map(i32::from);
    let mut z = [k[7]; DIMENSION];
    z[0] += 4 * k[0] - 2;
    for i in 1..7 {
        z[i] += 2 * k[i];
        z[0] += 2 * k[i];
    }
    let even = residual(z, m, 0);
    let odd = residual(z, m, 1);
    let energy = |r: Vector| r.into_iter().map(|x| i64::from(x).pow(2)).sum::<i64>();
    let mut result = if energy(even) < energy(odd) {
        even
    } else {
        odd
    };
    result[0] += 2;
    result
}

// Round to the requested parity, breaking half-way ties away from zero
// in the translated coordinates. Restore the D8 sum constraint by
// changing the first component with the largest rounding error.
fn residual(z: Vector, m: i32, parity: i32) -> Vector {
    let mut errors = [0i32; DIMENSION];
    let (mut sum, mut worst) = (0, 0);
    for (i, x) in z.into_iter().enumerate() {
        let delta = x - parity * m;
        let rounded = 2 * delta.signum() * ((delta.abs() + m) / (2 * m));
        errors[i] = delta - rounded * m;
        if errors[i].abs() > errors[worst].abs() {
            worst = i;
        }
        sum += rounded;
    }
    if sum % 4 != 0 {
        errors[worst] += if errors[worst] < 0 { 2 * m } else { -2 * m };
    }
    errors
}

// ISO/IEC 23003-3:2020 §7.12, Table 146 in A3 and A4 order.
// Q2 consists of the first 256 entries of Q3.
static Q3: [Leader; 38] = leaders(
    1 << 12,
    &[
        [1, 1, 1, 1, 1, 1, 1, 1],
        [2, 2, 0, 0, 0, 0, 0, 0],
        [4, 0, 0, 0, 0, 0, 0, 0],
        [2, 2, 2, 2, 0, 0, 0, 0],
        [3, 1, 1, 1, 1, 1, 1, 1],
        [4, 2, 2, 0, 0, 0, 0, 0],
        [4, 4, 0, 0, 0, 0, 0, 0],
        [6, 2, 0, 0, 0, 0, 0, 0],
        [8, 0, 0, 0, 0, 0, 0, 0],
    ],
);
static Q4: [Leader; 188] = leaders(
    1 << 16,
    &[
        [2, 2, 2, 2, 2, 2, 0, 0],
        [3, 3, 1, 1, 1, 1, 1, 1],
        [2, 2, 2, 2, 2, 2, 2, 2],
        [3, 3, 3, 1, 1, 1, 1, 1],
        [4, 2, 2, 2, 2, 0, 0, 0],
        [5, 1, 1, 1, 1, 1, 1, 1],
        [3, 3, 3, 3, 1, 1, 1, 1],
        [4, 2, 2, 2, 2, 2, 2, 0],
        [4, 4, 2, 2, 0, 0, 0, 0],
        [5, 3, 1, 1, 1, 1, 1, 1],
        [4, 4, 4, 0, 0, 0, 0, 0],
        [6, 2, 2, 2, 0, 0, 0, 0],
        [6, 4, 2, 0, 0, 0, 0, 0],
        [7, 1, 1, 1, 1, 1, 1, 1],
        [6, 6, 0, 0, 0, 0, 0, 0],
        [8, 2, 2, 0, 0, 0, 0, 0],
        [8, 4, 0, 0, 0, 0, 0, 0],
        [9, 1, 1, 1, 1, 1, 1, 1],
        [10, 2, 0, 0, 0, 0, 0, 0],
        [8, 8, 0, 0, 0, 0, 0, 0],
        [10, 6, 0, 0, 0, 0, 0, 0],
        [12, 0, 0, 0, 0, 0, 0, 0],
        [12, 4, 0, 0, 0, 0, 0, 0],
        [10, 10, 0, 0, 0, 0, 0, 0],
        [14, 2, 0, 0, 0, 0, 0, 0],
        [12, 8, 0, 0, 0, 0, 0, 0],
        [16, 0, 0, 0, 0, 0, 0, 0],
        [20, 0, 0, 0, 0, 0, 0, 0],
    ],
);

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn base_permutations_are_distinct_points_of_the_lattice() {
        // The worked Q3 example in §7.12 checks sign and permutation order.
        assert_eq!(permute(&Q3, 467), [0, 2, 2, 2, 0, -2, 0, 0]);
        let mut points = HashSet::new();
        for (book, size) in [(&Q3[..], 4096), (&Q4[..], 65536)] {
            for index in 0..size {
                let v = permute(book, index);
                assert_eq!(v.iter().sum::<i32>() % 4, 0);
                assert!(v.iter().all(|x| x & 1 == v[0] & 1));
                assert!(points.insert(v), "duplicate at {size}/{index}");
            }
        }
    }
}
