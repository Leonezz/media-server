//! RFC 6716 §4.3.4.1–2. The signed L1 sphere is ranked by sign,
//! then by the pulse count remaining after each coordinate.

use super::DecodeError;

// U(n,k) is the number of codewords with a strictly positive first
// coordinate. It is a symmetric Delannoy number D(n-1,k-1). A sphere has
// U(n,k) + U(n,k+1) entries. Every U with both indices >= 15 already
// overflows u32. All non-trivial sphere sizes are even, so MAX is a
// distinct sentinel for an alphabet too large for the range decoder.
const U: [[u32; 15]; 177] = {
    let mut table = [[0_u32; 15]; 177];
    table[0][0] = 1;
    let mut n = 1;
    while n < table.len() {
        let mut k = 1;
        while k < table[n].len() {
            table[n][k] = table[n - 1][k]
                .saturating_add(table[n][k - 1])
                .saturating_add(table[n - 1][k - 1]);
            k += 1;
        }
        n += 1;
    }
    table
};

fn positive(n: usize, k: usize) -> u32 {
    let (row, col) = (n.max(k), n.min(k));
    if col >= 15 { u32::MAX } else { U[row][col] }
}

fn count(n: usize, k: usize) -> u32 {
    positive(n, k).saturating_add(positive(n, k + 1))
}

/// The conservative log for a PVQ alphabet in eighths of a bit. Use
/// upward-rounded Q15 squaring to reproduce the normative pulse costs
/// (e.g. V(11,9) takes 178 eighths).
fn cost(size: u32) -> i32 {
    let exponent = size.ilog2();
    let mut value = ((u64::from(size) << 15).div_ceil(1 << exponent)) as u32;
    let mut eighths = 8 * exponent;
    for weight in [8, 4, 2, 1] {
        if value >= 65536 {
            eighths += weight;
            value = value.div_ceil(2);
        }
        value = (value * value).div_ceil(32768);
    }
    (eighths + u32::from(value != 32768)) as i32
}

fn pulses(level: usize) -> usize {
    if level < 8 {
        level
    } else {
        (8 + level % 8) << (level / 8 - 1)
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Book {
    pub pulses: usize,
    pub size: u32,
    pub cost: i32,
}

impl Book {
    fn at(n: usize, level: usize) -> Option<Self> {
        let pulses = pulses(level);
        let size = count(n, pulses);
        (size != u32::MAX).then(|| Self {
            pulses,
            size,
            cost: cost(size),
        })
    }

    fn max_level(n: usize) -> usize {
        let (mut lo, mut hi) = (0, 41);
        while hi - lo > 1 {
            let mid = (lo + hi) / 2;
            if count(n, pulses(mid)) == u32::MAX {
                hi = mid;
            } else {
                lo = mid;
            }
        }
        lo
    }

    pub fn max_cost(n: usize) -> i32 {
        cost(count(n, pulses(Self::max_level(n))))
    }

    pub fn nearest(n: usize, wanted: i32, available: i32) -> Self {
        let mut lower = Self {
            pulses: 0,
            size: 1,
            cost: 0,
        };
        let (mut lo, mut hi) = (0, 41);
        while hi - lo > 1 {
            let level = (hi + lo) / 2;
            if let Some(book) = Self::at(n, level)
                && book.cost < wanted
                && book.cost <= available
            {
                lo = level;
                lower = book;
            } else {
                hi = level;
            }
        }
        if hi <= 40
            && let Some(next) = Self::at(n, hi)
            && next.cost <= available
            && next.cost - wanted < wanted - lower.cost
        {
            next
        } else {
            lower
        }
    }

    /// Returns a mask of blocks with at least one pulse. Spreading must
    /// depend on the unrotated count, even if the rotation fills a zero.
    pub fn unpack(
        self,
        mut rank: u32,
        values: &mut [f32],
        blocks: usize,
    ) -> Result<u32, DecodeError> {
        if rank >= self.size {
            return Err(DecodeError::Invalid("CELT pyramid index"));
        }
        let n = values.len();
        let mut left = self.pulses;
        let mut mask = 0;
        for (i, x) in values.iter_mut().enumerate() {
            let boundary = positive(n - i, left + 1);
            let negative = rank >= boundary;
            if negative {
                rank -= boundary;
            }
            let old = left;
            while positive(n - i, left) > rank {
                left -= 1;
            }
            rank -= positive(n - i, left);
            let magnitude = (old - left) as f32;
            *x = if negative { -magnitude } else { magnitude };
            if old != left {
                mask |= 1 << (i / (n / blocks));
            }
        }
        Ok(mask)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn sphere_counts_and_codeword_order() {
        assert_eq!(count(2, 128), 512);
        assert_eq!(count(3, 2), 18);
        assert_eq!(cost(count(11, 9)), 178);
        assert_eq!(Book::max_level(176), 4);
        assert_eq!(Book::max_level(6), 35);
        let b = Book::at(2, 1).unwrap();
        let mut v = [0.0; 2];
        for (i, expected) in [[1., 0.], [0., 1.], [0., -1.], [-1., 0.]]
            .into_iter()
            .enumerate()
        {
            b.unpack(i as u32, &mut v, 1).unwrap();
            assert_eq!(v, expected);
        }
        assert!(b.unpack(4, &mut v, 1).is_err());
    }

    #[test]
    fn every_small_sphere_is_a_bijection() {
        for n in 2..=6 {
            for k in 1..=5 {
                let book = Book::at(n, k).unwrap();
                let mut seen = BTreeSet::new();
                for index in 0..book.size {
                    let mut v = vec![0.0; n];
                    let mask = book.unpack(index, &mut v, n).unwrap();
                    assert_eq!(v.iter().map(|x| x.abs()).sum::<f32>(), k as f32);
                    assert_eq!(
                        mask.count_ones() as usize,
                        v.iter().filter(|&&x| x != 0.).count()
                    );
                    assert!(seen.insert(v.iter().map(|&x| x as i8).collect::<Vec<_>>()));
                }
            }
        }
    }
}
