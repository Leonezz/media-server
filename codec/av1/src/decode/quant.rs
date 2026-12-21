//! AV1 §7.12.2–3. The syntax uses a compact coefficient rectangle even
//! when one of the inverse transform axes has 64 samples.

use super::quant_tables::{AC, DC, RECTANGLE, SQUARE};
use crate::headers::Quantization;

pub fn matrix_level(q: &Quantization, plane: usize, lossless: bool) -> u8 {
    if lossless || !q.using_qmatrix {
        15
    } else {
        [q.qm_y, q.qm_u, q.qm_v][plane]
    }
}

#[derive(Clone, Copy)]
pub(super) struct Quantizer {
    dc: i32,
    ac: i32,
    matrix: Option<usize>,
    limit: i32,
}

impl Quantizer {
    pub fn new(q: &Quantization, plane: usize, index: u8, depth: u8, lossless: bool) -> Self {
        let table = usize::from((depth - 8) / 2);
        let offset = |delta: i8| (i16::from(index) + i16::from(delta)).clamp(0, 255) as usize;
        let dc = offset([q.delta_q_y_dc, q.delta_q_u_dc, q.delta_q_v_dc][plane]);
        let ac = offset([0, q.delta_q_u_ac, q.delta_q_v_ac][plane]);
        let level = matrix_level(q, plane, lossless);
        Self {
            dc: i32::from(DC[table][dc]),
            ac: i32::from(AC[table][ac]),
            matrix: (level < 15).then_some(usize::from(level) * 2 + usize::from(plane > 0)),
            limit: 1 << (7 + depth),
        }
    }

    /// Writes dequantized levels in full transform layout, zeroing the
    /// high-frequency area. Magnitude truncation precedes signed division.
    pub fn expand(self, levels: &[i32], out: &mut [i32], width: usize, height: usize, kind: u8) {
        out.fill(0);
        let (w, h) = (width.min(32), height.min(32));
        debug_assert_eq!(levels.len(), w * h);
        let divisor = match width * height {
            0..=256 => 1,
            257..=1024 => 2,
            _ => 4,
        };
        let matrix = self.matrix.filter(|_| kind < super::tiles::IDTX);
        for (i, &level) in levels.iter().enumerate() {
            if level == 0 {
                continue;
            }
            let (x, y) = (i % w, i / w);
            let mut step = if i == 0 { self.dc } else { self.ac };
            if let Some(table) = matrix {
                step = (step * weight(table, w, h, x, y) + 16) >> 5;
            }
            let magnitude = ((u64::from(level.unsigned_abs()) * step as u64) & 0xff_ffff) as i32;
            out[y * width + x] =
                (level.signum() * (magnitude / divisor)).clamp(-self.limit, self.limit - 1);
        }
    }
}

fn weight(table: usize, w: usize, h: usize, x: usize, y: usize) -> i32 {
    let sample = |index: usize, ratio: usize| index * ratio + (ratio - 1) / 2;
    let value = if w == h {
        let a = sample(x.min(y), 32 / w);
        let b = sample(x.max(y), 32 / h);
        SQUARE[table][b * (b + 1) / 2 + a]
    } else {
        let (x, y) = if w < h { (x, y) } else { (y, x) };
        let col = sample(x, 16 / w.min(h));
        let row = sample(y, 32 / w.max(h));
        RECTANGLE[table][row * 16 + col]
    };
    i32::from(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_step_tables_and_signed_chroma_offsets() {
        let q = Quantization {
            delta_q_v_dc: 127,
            delta_q_v_ac: -128,
            ..Default::default()
        };
        for (depth, dc, ac) in [(8, 1336, 1828), (10, 5347, 7312), (12, 21387, 29247)] {
            let y = Quantizer::new(&q, 0, 255, depth, false);
            let v = Quantizer::new(&q, 2, 128, depth, false);
            assert_eq!((y.dc, y.ac, v.dc, v.ac), (dc, ac, dc, 4));
        }
    }

    #[test]
    fn lossless_and_identity_ignore_matrices() {
        let q = Quantization {
            using_qmatrix: true,
            ..Default::default()
        };
        let mut data = [0; 16];
        let level = Quantizer::new(&q, 0, 128, 8, false);
        level.expand(&[1; 16], &mut data, 4, 4, 0);
        assert_eq!(&data[..4], &[140, 237, 402, 534]);
        level.expand(&[1; 16], &mut data, 4, 4, 9);
        assert_eq!(&data[..4], &[140, 176, 176, 176]);
        assert_eq!(matrix_level(&q, 0, true), 15);
    }

    #[test]
    fn sign_and_compact_width_survive_large_rectangular_transforms() {
        let mut out = [-1; 64 * 16];
        let mut levels = [0; 32 * 16];
        levels[32] = -3;
        levels[33] = 1 << 22;
        let q = Quantizer::new(&Quantization::default(), 0, 0, 8, true);
        q.expand(&levels, &mut out, 64, 16, 0);
        assert_eq!((out[32], out[64], out[65]), (0, -6, 0));
    }
}
