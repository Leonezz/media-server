//! A transform block's coefficients (specification sections 6.4.24 to 6.4.26, and the token contexts of 9.3.2): read
//! in scan order as tokens and extra bits, each dequantized as it's read, as libvpx's `decode_coefs` does.

use super::syntax::Syntax;
use crate::decode::Vp9Error;
use crate::decode::block::MiInfo;
use crate::decode::bool_decoder::BoolDecoder;
use crate::decode::tables;
use crate::decode::tiles::FrameCtx;
use crate::decode::transform::{ADST_DCT, DCT_ADST};

/// The scan order and neighbours of a transform size and type.
pub(crate) fn scan(tx: u8, tx_type: u8) -> (&'static [u16], &'static [[u16; 2]]) {
    match (tx, tx_type) {
        (0, ADST_DCT) => (&tables::ROW_SCAN_4X4, &tables::ROW_NEIGHBORS_4X4),
        (0, DCT_ADST) => (&tables::COL_SCAN_4X4, &tables::COL_NEIGHBORS_4X4),
        (0, _) => (&tables::DEFAULT_SCAN_4X4, &tables::DEFAULT_NEIGHBORS_4X4),
        (1, ADST_DCT) => (&tables::ROW_SCAN_8X8, &tables::ROW_NEIGHBORS_8X8),
        (1, DCT_ADST) => (&tables::COL_SCAN_8X8, &tables::COL_NEIGHBORS_8X8),
        (1, _) => (&tables::DEFAULT_SCAN_8X8, &tables::DEFAULT_NEIGHBORS_8X8),
        (2, ADST_DCT) => (&tables::ROW_SCAN_16X16, &tables::ROW_NEIGHBORS_16X16),
        (2, DCT_ADST) => (&tables::COL_SCAN_16X16, &tables::COL_NEIGHBORS_16X16),
        (2, _) => (
            &tables::DEFAULT_SCAN_16X16,
            &tables::DEFAULT_NEIGHBORS_16X16,
        ),
        _ => (
            &tables::DEFAULT_SCAN_32X32,
            &tables::DEFAULT_NEIGHBORS_32X32,
        ),
    }
}

/// Reads `bits` bits with the probabilities in `probs`, most significant first.
fn extra(d: &mut BoolDecoder, probs: &[u8], bits: usize) -> u32 {
    probs.iter().take(bits).fold(0, |v, &p| {
        (v << 1) | u32::from(d.read(Syntax::F.coefficient_extra_bit, p))
    })
}

impl FrameCtx<'_> {
    /// Reads the coefficients of the transform block at (`x`, `y`) in `plane` into `self.coefs`, dequantized, and
    /// gives the end of block: how many were read in scan order.
    pub fn tokens(
        &mut self,
        d: &mut BoolDecoder,
        plane: usize,
        (x, y): (usize, usize),
        tx: u8,
        tx_type: u8,
        mi: &MiInfo,
    ) -> Result<usize, Vp9Error> {
        let (sx, sy) = if plane > 0 {
            (usize::from(self.ss_x), usize::from(self.ss_y))
        } else {
            (0, 0)
        };
        let max_x4 = (2 * self.mi_cols) >> sx;
        let max_y4 = (2 * self.mi_rows) >> sy;
        let (x4, y4) = (x >> 2, y >> 2);
        let mut above = 0u8;
        let mut left = 0u8;
        for i in 0..1usize << tx {
            if x4 + i < max_x4 {
                above |= self.above_nonzero[plane].get(x4 + i).copied().unwrap_or(0);
            }
            if y4 + i < max_y4 {
                left |= self.left_nonzero[plane][(y4 + i) & 15];
            }
        }
        let mut ctx = usize::from(above + left);
        let (scan, neighbors) = scan(tx, tx_type);
        let bands: &[u8] = if tx == 0 {
            &tables::COEFBAND_4X4
        } else {
            &tables::COEFBAND_8X8_PLUS
        };
        let max_eob = 16usize << (tx << 1);
        let ptype = usize::from(plane > 0);
        let reference = usize::from(mi.is_inter());
        let probs = &self.probs.coef[usize::from(tx)][ptype][reference];
        let counts = &mut self.counts.coef[usize::from(tx)][ptype][reference];
        let more_counts = &mut self.counts.more_coefs[usize::from(tx)][ptype][reference];
        let dq = self.dequant[usize::from(mi.segment_id & 7)][ptype];
        let dq_shift = u32::from(tx == 3);
        let bd = usize::from(self.bit_depth);
        let cache = &mut self.token_cache;
        let coefs = &mut self.coefs;
        let mut dqv = dq[0];
        let mut c = 0usize;
        while c < max_eob {
            let mut band = usize::from(bands[c]);
            let mut p = &probs[band][ctx];
            more_counts[band][ctx] += 1;
            if !d.read(Syntax::F.more_coefficients, p[0]) {
                counts[band][ctx][3] += 1;
                break;
            }
            while !d.read(Syntax::F.nonzero, p[1]) {
                counts[band][ctx][0] += 1;
                dqv = dq[1];
                cache[usize::from(scan[c])] = 0;
                c += 1;
                if c >= max_eob {
                    return Ok(c);
                }
                let nb = neighbors[c];
                ctx = (1
                    + usize::from(cache[usize::from(nb[0])])
                    + usize::from(cache[usize::from(nb[1])]))
                    >> 1;
                band = usize::from(bands[c]);
                p = &probs[band][ctx];
            }
            let pos = usize::from(scan[c]);
            let val: u32 = if !d.read(Syntax::F.greater_than_one, p[2]) {
                counts[band][ctx][1] += 1;
                cache[pos] = 1;
                1
            } else {
                counts[band][ctx][2] += 1;
                let pp = &tables::PARETO[usize::from(p[2].max(1)) - 1];
                if !d.read(Syntax::F.greater_than_four, pp[0]) {
                    if !d.read(Syntax::F.greater_than_two, pp[1]) {
                        cache[pos] = 2;
                        2
                    } else {
                        cache[pos] = 3;
                        3 + u32::from(d.read(Syntax::F.is_four, pp[2]))
                    }
                } else if !d.read(Syntax::F.greater_than_ten, pp[3]) {
                    cache[pos] = 4;
                    if !d.read(Syntax::F.category_2, pp[4]) {
                        5 + extra(d, &tables::CAT_PROBS[1], 1)
                    } else {
                        7 + extra(d, &tables::CAT_PROBS[2], 2)
                    }
                } else {
                    cache[pos] = 5;
                    if !d.read(Syntax::F.category_5_or_6, pp[5]) {
                        if !d.read(Syntax::F.category_4, pp[6]) {
                            11 + extra(d, &tables::CAT_PROBS[3], 3)
                        } else {
                            19 + extra(d, &tables::CAT_PROBS[4], 4)
                        }
                    } else if !d.read(Syntax::F.category_6, pp[7]) {
                        35 + extra(d, &tables::CAT_PROBS[5], 5)
                    } else {
                        // Category 6: the bits above 14 a higher bit depth adds, each with probability 255
                        let mut high = 0u32;
                        for _ in 0..bd.saturating_sub(8) {
                            high = (high << 1) | u32::from(d.read(Syntax::F.category_6_high, 255));
                        }
                        67 + ((high << 14) | extra(d, &tables::CAT_PROBS[6], 14))
                    }
                }
            };
            let v = ((i64::from(val) * i64::from(dqv)) >> dq_shift) as i32;
            let negative = d.bit(Syntax::F.coefficient_sign);
            coefs[pos] = if negative { v.wrapping_neg() } else { v };
            if let Some(samples) = self.inspection.as_mut().and_then(|i| i.samples.as_mut()) {
                let side = 4usize << tx;
                let stride = self.frame.planes[plane].stride;
                let cell = &mut samples.planes[plane][(y + pos / side) * stride + x + pos % side];
                cell.level = if negative { -(val as i32) } else { val as i32 };
                cell.dequantized = coefs[pos];
            }
            c += 1;
            if c < max_eob {
                let nb = neighbors[c];
                ctx = (1
                    + usize::from(cache[usize::from(nb[0])])
                    + usize::from(cache[usize::from(nb[1])]))
                    >> 1;
            }
            dqv = dq[1];
        }
        Ok(c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_and_neighbours_go_together() {
        for tx in 0..4u8 {
            for tx_type in 0..4u8 {
                let (scan, nb) = scan(tx, tx_type);
                let n = 16usize << (2 * tx);
                assert_eq!((scan.len(), nb.len()), (n, n));
                // Each neighbour comes earlier in the scan than the coefficient it's the neighbour of
                let mut seen = vec![false; n];
                for (c, &pos) in scan.iter().enumerate() {
                    if c > 0 {
                        assert!(
                            seen[usize::from(nb[c][0])] && seen[usize::from(nb[c][1])],
                            "tx {tx} type {tx_type} c {c}"
                        );
                    }
                    seen[usize::from(pos)] = true;
                }
            }
        }
    }

    #[test]
    fn extra_bits_read_most_significant_first() {
        let mut w = crate::decode::bool_decoder::writer::Writer::new();
        for (bit, p) in [true, false, true].into_iter().zip(tables::CAT_PROBS[3]) {
            w.write(p, bit);
        }
        let data = w.finish();
        let mut d = crate::decode::bool_decoder::test_decoder(&data);
        assert_eq!(extra(&mut d, &tables::CAT_PROBS[3], 3), 0b101);
    }
}
