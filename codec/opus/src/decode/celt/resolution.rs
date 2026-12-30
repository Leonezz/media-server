//! Time-frequency changes and inverse spreading, RFC 6716 §4.3.4.

use std::f32::consts::{FRAC_1_SQRT_2, FRAC_PI_4};

use super::{BANDS, CeltSymbols, Geometry, RangeDecoder, Result};

pub(super) fn changes(
    g: Geometry,
    rd: &mut RangeDecoder<'_>,
    transient: bool,
) -> Result<[i8; BANDS]> {
    // Tables 60–63. Index by LM, transient, selector and differential bit.
    const TF: [[[[i8; 2]; 2]; 2]; 4] = [
        [[[0, -1], [0, -1]], [[0, -1], [0, -1]]],
        [[[0, -1], [0, -2]], [[1, 0], [1, -1]]],
        [[[0, -2], [0, -3]], [[2, 0], [1, -1]]],
        [[[0, -2], [0, -3]], [[3, 0], [1, -1]]],
    ];
    let table = TF[g.lm][usize::from(transient)];
    let mut limit = rd.storage() as u32 * 8;
    let mut price = if transient { 2 } else { 4 };
    let selector = g.lm > 0 && rd.tell() + price < limit;
    limit -= u32::from(selector);
    let mut choices = [false; BANDS];
    let mut active = false;
    rd.field(CeltSymbols::F.tf_change);
    for i in g.bands() {
        if rd.tell() + price <= limit {
            rd.group(CeltSymbols::F.time_frequency, i as u32);
            active ^= rd.bit_logp(price)?;
        }
        choices[i] = active;
        price = if transient { 4 } else { 5 };
    }
    let any = usize::from(choices.contains(&true));
    rd.group(CeltSymbols::F.tf_selector, 0);
    rd.field(CeltSymbols::F.tf_select);
    let alt = selector && table[0][any] != table[1][any] && rd.bit_logp(1)?;
    Ok(choices.map(|bit| table[usize::from(alt)][usize::from(bit)]))
}

fn haar(v: &mut [f32], stride: usize) {
    for pair in v.chunks_exact_mut(2 * stride) {
        let (low, high) = pair.split_at_mut(stride);
        for (x, y) in low.iter_mut().zip(high) {
            (*x, *y) = ((*x + *y) * FRAC_1_SQRT_2, (*x - *y) * FRAC_1_SQRT_2);
        }
    }
}

/// Coefficients are in frequency order at synthesis, block order for PVQ.
/// A lower band used to supply missing bins must take the inverse route.
#[derive(Clone, Copy)]
pub(super) struct Resolution {
    pub blocks: usize,
    original: usize,
    merged: usize,
}

impl Resolution {
    pub fn new(n: usize, original: usize, tf: i8) -> Self {
        let merged = tf.max(0) as usize;
        let divided = ((-tf).max(0) as u32).min((n / original).trailing_zeros());
        Self {
            blocks: (original >> merged) << divided,
            original,
            merged,
        }
    }

    // Sequency order of the Walsh basis for a long block.
    fn column(self, i: usize) -> usize {
        if self.original > 1 {
            return i;
        }
        let reverse = i.reverse_bits() >> (usize::BITS - self.blocks.ilog2());
        let mut gray = reverse;
        let mut binary = 0;
        while gray > 0 {
            binary ^= gray;
            gray >>= 1;
        }
        self.blocks - 1 - binary
    }

    fn reorder(self, v: &mut [f32], to_pvq: bool) {
        if self.blocks == 1 {
            return;
        }
        let columns = self.blocks << self.merged;
        let rows = v.len() / columns;
        let mut tmp = [0.0; 176];
        tmp[..v.len()].copy_from_slice(v);
        for column in 0..columns {
            let base = self.column(column) * rows;
            for row in 0..rows {
                let bin = column + row * columns;
                if to_pvq {
                    v[base + row] = tmp[bin];
                } else {
                    v[bin] = tmp[base + row];
                }
            }
        }
    }

    pub fn prepare(self, fold: &mut [f32], mut fill: u32) -> u32 {
        let mut blocks = self.original;
        for step in 0..self.merged {
            haar(fold, 1 << step);
            blocks /= 2;
            let mut merged = 0;
            for i in 0..blocks {
                if fill & (3 << (i * 2)) != 0 {
                    merged |= 1 << i;
                }
            }
            fill = merged;
        }
        while blocks < self.blocks {
            haar(fold, blocks);
            fill |= fill << blocks;
            blocks <<= 1;
        }
        self.reorder(fold, true);
        fill
    }

    pub fn restore(self, v: &mut [f32], mut mask: u32) -> u32 {
        self.reorder(v, false);
        let mut blocks = self.blocks;
        while blocks > self.original {
            blocks /= 2;
            mask |= mask >> blocks;
            haar(v, blocks);
        }
        for level in 0..self.merged {
            let mut both = 0;
            for i in 0..blocks {
                if mask & (1 << i) != 0 {
                    both |= 3 << (i * 2);
                }
            }
            mask = both;
            blocks *= 2;
            haar(v, 1 << level);
        }
        mask & ((1 << self.original) - 1)
    }
}

/// Inverse spreading is a sequence of 2D rotations. Each offset class
/// has its own turnaround point, so the final pair rotates only once.
fn rotate(v: &mut [f32], step: usize, c: f32, s: f32) {
    let end = v.len() - step;
    for i in (0..end).chain((0..end.saturating_sub(step)).rev()) {
        let (a, b) = (v[i], v[i + step]);
        v[i] = c * a - s * b;
        v[i + step] = c * b + s * a;
    }
}

// The first entry is unused because code zero bypasses rotation.
decoder_table! {
    Spread, "opus.celt.spread", "Table 59", SPREAD_FACTOR: [usize; 4],
    [
        (0, 0, "Disable spreading and leave the normalized vector unrotated.", "None"),
        (1, 15, "Rotation factor for light spreading."),
        (2, 10, "Rotation factor for normal spreading."),
        (3, 5, "Rotation factor for aggressive spreading."),
    ]
}

pub(super) fn spread(v: &mut [f32], blocks: usize, pulses: usize, spread: u8) {
    if spread == 0 || 2 * pulses >= v.len() {
        return;
    }
    let factor = SPREAD_FACTOR[spread as usize];
    let ratio = v.len() as f32 / (v.len() + factor * pulses) as f32;
    let (s, c) = (FRAC_PI_4 * ratio * ratio).sin_cos();
    let len = v.len() / blocks;
    for block in v.chunks_exact_mut(len) {
        if len >= 8 {
            rotate(block, (len as f32).sqrt().round() as usize, s, c);
        }
        rotate(block, 1, c, s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walsh_sequency_and_transform_round_trip() {
        let r = Resolution::new(32, 1, -3);
        assert_eq!(
            (0..8).map(|i| r.column(i)).collect::<Vec<_>>(),
            [7, 0, 4, 3, 6, 1, 5, 2]
        );
        for (n, blocks, tf) in [
            (24, 1, -3),
            (16, 8, 1),
            (32, 8, 3),
            (22, 1, -2),
            (24, 8, 0),
            (96, 8, -1),
        ] {
            let mut v = (0..n).map(|i| (i as f32).sin()).collect::<Vec<_>>();
            let before = v.clone();
            let change = Resolution::new(n, blocks, tf);
            let fill = change.prepare(&mut v, (1 << blocks) - 1);
            assert_eq!(change.restore(&mut v, fill), (1 << blocks) - 1);
            assert!(before.iter().zip(v).all(|(a, b)| (a - b).abs() < 1e-6));
        }
    }
}
