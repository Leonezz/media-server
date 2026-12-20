//! Intra prediction (specification section 8.5.1): a transform block predicted from the decoded samples above and to
//! its left, by one of ten modes. Edges that aren't there are filled with values just below or above the middle of
//! the sample range, and the row above reaches past the decoded area as its last sample.

use crate::decode::block::{
    D45_PRED, D63_PRED, D117_PRED, D135_PRED, D153_PRED, D207_PRED, H_PRED, TM_PRED, V_PRED,
};
use crate::decode::picture::FramePlane;

/// Which edges a transform block has, and the last decoded sample across and down in its plane.
pub struct Edges {
    pub have_left: bool,
    pub have_above: bool,
    /// The block has more of itself to the right, so the row above goes on past this transform block.
    pub not_on_right: bool,
    pub max_x: usize,
    pub max_y: usize,
}

#[inline]
fn avg2(a: u16, b: u16) -> u16 {
    ((u32::from(a) + u32::from(b) + 1) >> 1) as u16
}

#[inline]
fn avg3(a: u16, b: u16, c: u16) -> u16 {
    ((u32::from(a) + 2 * u32::from(b) + u32::from(c) + 2) >> 2) as u16
}

/// Predicts the `4 << tx` square block at (`x`, `y`) in `plane` with `mode`.
pub fn predict(
    plane: &mut FramePlane,
    x: usize,
    y: usize,
    tx: u8,
    mode: u8,
    e: &Edges,
    bit_depth: u8,
) {
    let size = 4usize << tx;
    let stride = plane.stride;
    let base = 1u32 << (bit_depth - 1);
    let data = &mut plane.data;
    // above[0] is aboveRow[-1]
    let mut above = [0u16; 65];
    let mut left = [0u16; 32];
    if !e.have_above {
        above[1..=2 * size].fill((base - 1) as u16);
    } else {
        let row = (y - 1) * stride;
        for i in 0..size {
            above[1 + i] = data[row + (x + i).min(e.max_x)];
        }
        for i in size..2 * size {
            above[1 + i] = if e.not_on_right && tx == 0 {
                data[row + (x + i).min(e.max_x)]
            } else {
                above[size]
            };
        }
    }
    above[0] = if e.have_above && e.have_left {
        data[(y - 1) * stride + (x - 1).min(e.max_x)]
    } else if e.have_above {
        (base + 1) as u16
    } else {
        (base - 1) as u16
    };
    if e.have_left {
        for (i, l) in left.iter_mut().enumerate().take(size) {
            *l = data[(y + i).min(e.max_y) * stride + x - 1];
        }
    } else {
        left[..size].fill((base + 1) as u16);
    }
    let a = |i: isize| above[(i + 1) as usize];
    let mut pred = [[0u16; 32]; 32];
    match mode {
        V_PRED => {
            for row in pred.iter_mut().take(size) {
                row[..size].copy_from_slice(&above[1..=size]);
            }
        }
        H_PRED => {
            for (i, row) in pred.iter_mut().enumerate().take(size) {
                row[..size].fill(left[i]);
            }
        }
        D207_PRED => {
            pred[size - 1][..size].fill(left[size - 1]);
            for i in 0..size - 1 {
                pred[i][0] = avg2(left[i], left[i + 1]);
            }
            for i in 0..size.saturating_sub(2) {
                pred[i][1] = avg3(left[i], left[i + 1], left[i + 2]);
            }
            pred[size - 2][1] = avg3(left[size - 2], left[size - 1], left[size - 1]);
            for j in 2..size {
                for i in (0..size - 1).rev() {
                    pred[i][j] = pred[i + 1][j - 2];
                }
            }
        }
        D45_PRED => {
            for (i, row) in pred.iter_mut().enumerate().take(size) {
                for (j, p) in row.iter_mut().enumerate().take(size) {
                    let k = (i + j) as isize;
                    *p = if i + j + 2 < size * 2 {
                        avg3(a(k), a(k + 1), a(k + 2))
                    } else {
                        a(2 * size as isize - 1)
                    };
                }
            }
        }
        D63_PRED => {
            for (i, row) in pred.iter_mut().enumerate().take(size) {
                for (j, p) in row.iter_mut().enumerate().take(size) {
                    let k = (i / 2 + j) as isize;
                    *p = if i & 1 != 0 {
                        avg3(a(k), a(k + 1), a(k + 2))
                    } else {
                        avg2(a(k), a(k + 1))
                    };
                }
            }
        }
        D117_PRED => {
            for (j, p) in pred[0].iter_mut().enumerate().take(size) {
                *p = avg2(a(j as isize - 1), a(j as isize));
            }
            pred[1][0] = avg3(left[0], a(-1), a(0));
            for (j, p) in pred[1].iter_mut().enumerate().take(size).skip(1) {
                *p = avg3(a(j as isize - 2), a(j as isize - 1), a(j as isize));
            }
            pred[2][0] = avg3(a(-1), left[0], left[1]);
            for i in 3..size {
                pred[i][0] = avg3(left[i - 3], left[i - 2], left[i - 1]);
            }
            for i in 2..size {
                for j in 1..size {
                    pred[i][j] = pred[i - 2][j - 1];
                }
            }
        }
        D135_PRED => {
            pred[0][0] = avg3(left[0], a(-1), a(0));
            for (j, p) in pred[0].iter_mut().enumerate().take(size).skip(1) {
                *p = avg3(a(j as isize - 2), a(j as isize - 1), a(j as isize));
            }
            pred[1][0] = avg3(a(-1), left[0], left[1]);
            for i in 2..size {
                pred[i][0] = avg3(left[i - 2], left[i - 1], left[i]);
            }
            for i in 1..size {
                for j in 1..size {
                    pred[i][j] = pred[i - 1][j - 1];
                }
            }
        }
        D153_PRED => {
            pred[0][0] = avg2(left[0], a(-1));
            for i in 1..size {
                pred[i][0] = avg2(left[i - 1], left[i]);
            }
            pred[0][1] = avg3(left[0], a(-1), a(0));
            pred[1][1] = avg3(a(-1), left[0], left[1]);
            for i in 2..size {
                pred[i][1] = avg3(left[i - 2], left[i - 1], left[i]);
            }
            for (j, p) in pred[0].iter_mut().enumerate().take(size).skip(2) {
                *p = avg3(a(j as isize - 3), a(j as isize - 2), a(j as isize - 1));
            }
            for i in 1..size {
                for j in 2..size {
                    pred[i][j] = pred[i - 1][j - 2];
                }
            }
        }
        TM_PRED => {
            let max = (1i32 << bit_depth) - 1;
            for (row, &l) in pred.iter_mut().zip(&left).take(size) {
                for (j, p) in row.iter_mut().enumerate().take(size) {
                    *p = (i32::from(a(j as isize)) + i32::from(l) - i32::from(a(-1))).clamp(0, max)
                        as u16;
                }
            }
        }
        _ => {
            // DC_PRED: the average of the edges there are
            let log2 = tx as u32 + 2;
            let sum_left: u32 = left[..size].iter().map(|&v| u32::from(v)).sum();
            let sum_above: u32 = above[1..=size].iter().map(|&v| u32::from(v)).sum();
            let v = match (e.have_left, e.have_above) {
                (true, true) => (sum_left + sum_above + size as u32) >> (log2 + 1),
                (true, false) => (sum_left + (1 << (log2 - 1))) >> log2,
                (false, true) => (sum_above + (1 << (log2 - 1))) >> log2,
                (false, false) => base,
            } as u16;
            for row in pred.iter_mut().take(size) {
                row[..size].fill(v);
            }
        }
    }
    for (i, row) in pred.iter().enumerate().take(size) {
        let at = (y + i) * stride + x;
        if let Some(dst) = data.get_mut(at..at + size) {
            dst.copy_from_slice(&row[..size]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::block::DC_PRED;
    use crate::decode::header::ColorConfig;
    use crate::decode::picture::Frame;

    fn frame() -> Frame {
        let mut f = Frame::new(64, 64, ColorConfig::default());
        let p = &mut f.planes[0];
        for y in 0..64 {
            for x in 0..64 {
                p.data[y * p.stride + x] = (x * 3 + y * 5) as u16 % 256;
            }
        }
        f
    }

    fn edges(have_left: bool, have_above: bool) -> Edges {
        Edges {
            have_left,
            have_above,
            not_on_right: false,
            max_x: 63,
            max_y: 63,
        }
    }

    fn block(f: &Frame, x: usize, y: usize, n: usize) -> Vec<u16> {
        let p = &f.planes[0];
        (0..n)
            .flat_map(|i| p.data[(y + i) * p.stride + x..][..n].to_vec())
            .collect()
    }

    #[test]
    fn dc_prediction_averages_the_edges_it_has() {
        let mut f = frame();
        predict(&mut f.planes[0], 0, 0, 1, DC_PRED, &edges(false, false), 8);
        assert!(block(&f, 0, 0, 8).iter().all(|&v| v == 128));
        let mut f = frame();
        // Above row at y 7, x 8..15: 8*3+35 .. 15*3+35 = 59..80, sum = 8 * 59 + 3 * 28 = 556; plus left column at
        // x 7, y 8..15: 21+40 .. 21+75 = 61..96 step 5, sum = 8 * 61 + 5 * 28 = 628; (1184 + 8) >> 4 = 74
        predict(&mut f.planes[0], 8, 8, 1, DC_PRED, &edges(true, true), 8);
        assert!(block(&f, 8, 8, 8).iter().all(|&v| v == 74));
    }

    #[test]
    fn directional_modes_copy_their_edges() {
        let mut f = frame();
        predict(&mut f.planes[0], 8, 8, 0, V_PRED, &edges(true, true), 8);
        let above: Vec<u16> = (8..12).map(|x| (x * 3 + 35) as u16).collect();
        assert_eq!(
            block(&f, 8, 8, 4),
            [above.clone(), above.clone(), above.clone(), above].concat()
        );
        let mut f = frame();
        predict(&mut f.planes[0], 8, 8, 0, H_PRED, &edges(true, true), 8);
        let b = block(&f, 8, 8, 4);
        assert_eq!(b[0], (21 + 40) as u16);
        assert_eq!(b[15], (21 + 55) as u16);
        // Without edges, at 10 bits: 511 above, 513 to the left
        let mut f = frame();
        predict(&mut f.planes[0], 0, 0, 0, TM_PRED, &edges(false, false), 10);
        assert!(block(&f, 0, 0, 4).iter().all(|&v| v == 513 + 511 - 511));
    }

    #[test]
    fn every_mode_at_every_size_stays_in_its_block() {
        for tx in 0..4u8 {
            for mode in 0..10 {
                let mut f = frame();
                let before = f.planes[0].data.clone();
                predict(
                    &mut f.planes[0],
                    32,
                    32,
                    tx.min(2),
                    mode,
                    &edges(true, true),
                    8,
                );
                let n = 4usize << tx.min(2);
                for (i, (&a, &b)) in before.iter().zip(&f.planes[0].data).enumerate() {
                    let (x, y) = (i % 64, i / 64);
                    if !(32..32 + n).contains(&x) || !(32..32 + n).contains(&y) {
                        assert_eq!(a, b, "mode {mode} tx {tx} at ({x}, {y})");
                    }
                }
            }
        }
    }
}
