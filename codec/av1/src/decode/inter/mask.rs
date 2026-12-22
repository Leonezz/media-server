//! Spatial and temporal blend weights, AV1 §§7.11.3.11–15.
//! A wedge/difference mask belongs to the luma block and is averaged
//! over the corresponding 2×2 entries for each 4:2:0 chroma sample.

use super::{
    super::{frame::Area, intra::round2, reconstruct::Context, tiles::Leaf},
    tables,
};
use crate::headers::relative_dist;

pub(super) fn distance(ctx: &Context<'_>, b: &Leaf) -> i32 {
    let [d1, d0] = b.ref_frame.map(|r| {
        let hint = ctx.header.ref_order_hint[r as usize - 1];
        relative_dist(hint, ctx.header.order_hint, ctx.seq.tools.order_hint_bits)
            .abs()
            .min(31)
    });
    let (near, far) = (d0.min(d1), d0.max(d1));
    let category = if near == 0 {
        3
    } else {
        [3, 5, 7]
            .into_iter()
            .position(|t| near * t > 2 * far)
            .unwrap_or(3)
    };
    let weight = [9, 11, 12, 13][category];
    if d0 <= d1 { 16 - weight } else { weight }
}

pub(super) fn intra(area: Area, mode: u8, x: usize, y: usize) -> i32 {
    let n = match mode {
        0 => return 32,
        1 => y,
        2 => x,
        _ => x.min(y),
    };
    tables::INTRA_WEIGHT[n * (128 / area.w.max(area.h))]
}

pub(super) fn difference(a: i32, b: i32, bits: u32, invert: bool) -> i32 {
    let value = (38 + round2((a - b).abs(), bits) / 16).min(64);
    if invert { 64 - value } else { value }
}

pub(super) fn at(mask: &[u8], area: Area, x: usize, y: usize) -> i32 {
    // Average the corresponding luma mask exactly once (§7.11.3.12).
    let stride = area.w << area.sx;
    let start = (y << area.sy) * stride + (x << area.sx);
    let mut sum = 0;
    for dy in 0..=area.sy {
        for dx in 0..=area.sx {
            sum += i32::from(mask[start + dy * stride + dx]);
        }
    }
    round2(sum, (area.sx + area.sy) as u32)
}

fn specification(w: usize, h: usize, index: u8) -> (u8, usize, usize) {
    // (direction, horizontal displacement, vertical displacement) in eighths.
    match index {
        0..=3 => (index + 2, 4, 4),
        4..=7 => {
            let entries = match h.cmp(&w) {
                std::cmp::Ordering::Greater => [(0, 4, 2), (0, 4, 4), (0, 4, 6), (1, 4, 4)],
                std::cmp::Ordering::Less => [(1, 2, 4), (1, 4, 4), (1, 6, 4), (0, 4, 4)],
                std::cmp::Ordering::Equal => [(0, 4, 2), (0, 4, 6), (1, 2, 4), (1, 6, 4)],
            };
            entries[usize::from(index - 4)]
        }
        8..=11 => (
            if index < 10 { 2 } else { 5 },
            4,
            if index & 1 == 0 { 2 } else { 6 },
        ),
        _ => (
            if index < 14 { 3 } else { 4 },
            if index & 1 == 0 { 2 } else { 6 },
            4,
        ),
    }
}

fn master(direction: u8, x: usize, y: usize) -> i32 {
    let diagonal = |x: usize, y: usize| {
        let i = (x + y.div_ceil(2)).saturating_sub(16).min(63);
        if y & 1 == 0 {
            tables::EVEN[i]
        } else {
            tables::ODD[i]
        }
    };
    match direction {
        0 => tables::VERTICAL[y],
        1 => tables::VERTICAL[x],
        2 => diagonal(y, x),
        3 => diagonal(x, y),
        4 => 64 - diagonal(63 - x, y),
        _ => 64 - diagonal(63 - y, x),
    }
}

pub(super) fn wedge(w: usize, h: usize, index: u8, sign: bool) -> Vec<u8> {
    let (direction, dx, dy) = specification(w, h, index);
    let sample = |x: usize, y: usize| master(direction, 32 - dx * w / 8 + x, 32 - dy * h / 8 + y);
    let edge = (0..w)
        .map(|x| sample(x, 0))
        .chain((1..h).map(|y| sample(0, y)))
        .sum::<i32>();
    let len = (w + h - 1) as i32;
    let flip = (edge + len / 2) / len < 32;
    (0..w * h)
        .map(|i| {
            let m = sample(i % w, i / w);
            (if flip == sign { m } else { 64 - m }) as u8
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wedge_sign_changes_only_the_sides_of_the_blend() {
        for (w, h) in [(8, 8), (16, 8), (8, 32), (32, 32)] {
            for i in 0..16 {
                let p = wedge(w, h, i, false);
                let q = wedge(w, h, i, true);
                assert!(p.iter().zip(&q).all(|(a, b)| *a + *b == 64));
                let n = w + h - 1;
                let edge = p[..w]
                    .iter()
                    .chain(p[w..].iter().step_by(w))
                    .map(|&v| usize::from(v))
                    .sum::<usize>();
                assert!((edge + n / 2) / n >= 32);
            }
        }
    }
}
