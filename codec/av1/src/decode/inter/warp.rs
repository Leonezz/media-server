//! Affine prediction (AV1 §§7.11.3.5–8). Fit a local model to the decoded
//! motion samples or use a signaled global model, then split either model
//! into horizontal and vertical shears. Reconstruction and inspection both
//! obtain the exact integer filters for the requested output sample.
use super::{
    Kernel,
    tables::{RECIPROCAL, WARPED},
};
use crate::decode::tiles::Leaf;

const ONE: i64 = 1 << 16;

/// The AV1 reciprocal approximation is part of the decoding process. An
/// exact floating-point division would change some of the selected phases.
struct Reciprocal {
    factor: i64,
    shift: u32,
}

impl Reciprocal {
    fn new(d: i64) -> Option<Self> {
        let value = d.unsigned_abs();
        let n = value.checked_ilog2()?;
        let rest = value - (1u64 << n);
        let index = if n > 8 {
            (rest + (1 << (n - 9))) >> (n - 8)
        } else {
            rest << (8 - n)
        };
        Some(Self {
            factor: d.signum() * i64::from(RECIPROCAL[index as usize]),
            shift: n + 14,
        })
    }

    fn divide(&self, numerator: i64, fractional_bits: u32) -> i64 {
        let product = i128::from(numerator) * i128::from(self.factor);
        if self.shift <= fractional_bits {
            return (product << (fractional_bits - self.shift)) as i64;
        }
        let shift = self.shift - fractional_bits;
        let rounded = (product.abs() + (1 << (shift - 1))) >> shift;
        (product.signum() * rounded) as i64
    }
}

#[derive(Debug, Copy, Clone)]
pub struct Warp {
    params: [i32; 6],
    shear: [i32; 4],
}

impl Warp {
    pub(super) fn global(params: [i32; 6]) -> Option<Self> {
        let [_, _, a, b, c, d] = params.map(i64::from);
        let divisor = Reciprocal::new(a)?;
        let reduced = |v: i64| {
            let value = v.clamp(-32768, 32767);
            (value.signum() * ((value.abs() + 32) >> 6) * 64) as i32
        };
        let alpha = reduced(a - ONE);
        let beta = reduced(b);
        let gamma = reduced(divisor.divide(c * ONE, 0));
        let delta = reduced(d - divisor.divide(b * c, 0) - ONE);
        // These inequalities also bound every warped-filter index to 0..=192.
        if 4 * alpha.abs() + 7 * beta.abs() >= ONE as i32
            || 4 * gamma.abs() + 4 * delta.abs() >= ONE as i32
        {
            return None;
        }
        Some(Self {
            params,
            shear: [alpha, beta, gamma, delta],
        })
    }

    pub(super) fn local(block: &Leaf) -> Option<Self> {
        let samples = block.warp_samples.as_deref()?;
        let x = i64::from(block.x) + i64::from(block.width) / 2 - 1;
        let y = i64::from(block.y) + i64::from(block.height) / 2 - 1;
        let [mv_y, mv_x] = block.mv[0].map(i64::from);
        // The normal matrix is symmetric. Keep only its three independent
        // entries and solve the two right-hand sides with the same divisor.
        let (mut xx, mut xy, mut yy) = (0, 0, 0);
        let mut bx = [0; 2];
        let mut by = [0; 2];
        let product = |a: i64, b: i64| ((a * b) >> 2) + a + b;
        for sample in samples {
            let sx = i64::from(sample.source[0]) - 8 * x;
            let sy = i64::from(sample.source[1]) - 8 * y;
            let dx = i64::from(sample.reference[0]) - 8 * x - mv_x;
            let dy = i64::from(sample.reference[1]) - 8 * y - mv_y;
            if (sx - dx).abs() >= 256 || (sy - dy).abs() >= 256 {
                continue;
            }
            xx += product(sx, sx) + 8;
            xy += product(sx, sy) + 4;
            yy += product(sy, sy) + 8;
            bx[0] += product(sx, dx) + 8;
            bx[1] += product(sy, dx) + 4;
            by[0] += product(sx, dy) + 4;
            by[1] += product(sy, dy) + 8;
        }
        let divisor = Reciprocal::new(xx * yy - xy * xy)?;
        let solve = |v: i64, identity: i64| {
            divisor
                .divide(v, 16)
                .clamp(identity - 8191, identity + 8191)
        };
        let a = solve(yy * bx[0] - xy * bx[1], ONE);
        let b = solve(xx * bx[1] - xy * bx[0], 0);
        let c = solve(yy * by[0] - xy * by[1], 0);
        let d = solve(xx * by[1] - xy * by[0], ONE);
        let trans = |v: i64| v.clamp(-(1 << 23), (1 << 23) - 1);
        let tx = trans(mv_x * (ONE / 8) - x * (a - ONE) - y * b);
        let ty = trans(mv_y * (ONE / 8) - x * c - y * (d - ONE));
        Self::global([tx, ty, a, b, c, d].map(|v| v as i32))
    }

    pub(super) fn kernel(
        &self,
        origin: [usize; 2],
        point: [usize; 2],
        (sub_x, sub_y): (usize, usize),
    ) -> Kernel {
        // The center of each 8x8 patch is projected once, even for a patch
        // clipped to the right or bottom boundary of the prediction block.
        let [x, y] = point.map(|v| v as i64);
        let dx = ((x - origin[0] as i64) & 7) - 4;
        let dy = ((y - origin[1] as i64) & 7) - 4;
        let cx = (x - dx) << sub_x;
        let cy = (y - dy) << sub_y;
        let [tx, ty, a, b, c, d] = self.params.map(i64::from);
        let x4 = (a * cx + b * cy + tx) >> sub_x;
        let y4 = (c * cx + d * cy + ty) >> sub_y;
        let [alpha, beta, gamma, delta] = self.shear.map(i64::from);
        // Filter phases use Round2 (ties toward +infinity), unlike the
        // signed rounding used while estimating the matrix.
        let filter = |phase: i64| WARPED[(64 + ((phase + 512) >> 10)) as usize];
        let sx = (x4 & (ONE - 1)) + alpha * dx;
        let sy = (y4 & (ONE - 1)) + gamma * dx + delta * dy;
        Kernel {
            center: [(x4 >> 16) + dx, (y4 >> 16) + dy],
            horizontal: std::array::from_fn(|j| filter(sx + beta * (dy + j as i64 - 3))),
            vertical: filter(sy),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::tiles::WarpSample;

    #[test]
    fn fractional_translation_preserves_pixel_and_chroma_origins() {
        let warp = Warp::global([24576, -8192, 65536, 0, 0, 65536]).unwrap();
        for sample in [[12, 12], [19, 19], [20, 20], [26, 29]] {
            let [x, y] = sample.map(|v| v as i64);
            for (sx, sy) in [(0, 0), (1, 0), (1, 1)] {
                let k = warp.kernel([12, 12], sample, (sx, sy));
                assert_eq!(k.center, [x, y - 1]);
                assert_eq!(k.horizontal, [WARPED[64 + (24 >> sx)]; 8]);
                assert_eq!(k.vertical, WARPED[128 - (8 >> sy)]);
            }
        }
    }

    #[test]
    fn shear_changes_each_horizontal_row_and_uses_the_plane_grid() {
        // x' = x + y/64, y' = y - x/32. Removing the first shear leaves
        // 1/2048 in the vertical scale, rounded up to one 1/1024 step.
        let warp = Warp::global([0, 0, 65536, 1024, -2048, 65536]).unwrap();
        assert_eq!(warp.shear, [0, 1024, -2048, 64]);
        let y = warp.kernel([0, 0], [0, 0], (0, 0));
        assert_eq!(y.center, [0, -1]);
        assert_eq!(y.horizontal, std::array::from_fn(|j| WARPED[61 + j]));
        assert_eq!(y.vertical, WARPED[128]);

        let uv = warp.kernel([8, 8], [11, 10], (1, 1));
        assert_eq!(uv.center, [11, 9]);
        assert_eq!(uv.horizontal, std::array::from_fn(|j| WARPED[71 + j]));
        assert_eq!(uv.vertical, WARPED[106]);
    }

    #[test]
    fn invalid_shears_and_outlier_only_fits_are_rejected() {
        assert!(Warp::global([0; 6]).is_none());
        assert!(Warp::global([0, 0, 65536, 10000, 0, 65536]).is_none());
        assert!(Warp::global([0, 0, 65536, 0, 16384, 65536]).is_none());
        let block = Leaf {
            width: 8,
            height: 8,
            warp_samples: Some(Box::new([WarpSample {
                source: [24, -40],
                reference: [280, -40],
            }])),
            ..Leaf::default()
        };
        assert!(Warp::local(&block).is_none());
    }

    #[test]
    fn local_translation_is_anchored_at_the_block_midpoint() {
        let block = Leaf {
            x: 8,
            y: 8,
            width: 8,
            height: 8,
            mv: [[-8, 16], [0, 0]],
            warp_samples: Some(Box::new([
                WarpSample {
                    source: [24, 88],
                    reference: [40, 80],
                },
                WarpSample {
                    source: [88, 24],
                    reference: [104, 16],
                },
            ])),
            ..Leaf::default()
        };
        let w = Warp::local(&block).unwrap();
        let [tx, ty, a, b, c, d] = w.params.map(i64::from);
        assert_eq!(tx + 11 * (a + b), 13 * ONE);
        assert_eq!(ty + 11 * (c + d), 10 * ONE);
    }
}
