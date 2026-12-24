//! Reference precision, separable inverse transform. Retain the fractional
//! part of every dequantized coefficient through both passes (RDD 36 7.3–5).
use std::f64::consts::{FRAC_1_SQRT_2, PI};

pub(super) struct Transform {
    basis: [[f64; 8]; 8],
    scale: f64,
    max: f64,
}

impl Transform {
    pub(super) fn new(depth: u8) -> Self {
        let basis = std::array::from_fn(|x| {
            std::array::from_fn(|u| {
                if u == 0 {
                    0.5 * FRAC_1_SQRT_2
                } else {
                    0.5 * ((2 * x + 1) as f64 * u as f64 * PI / 16.0).cos()
                }
            })
        });
        let scale = f64::from(1u16 << (depth - 9));
        // Use the complete component range allowed by 7.5.1. The caller
        // may need to inspect excursions beyond the nominal video levels.
        Self {
            basis,
            scale,
            max: 512. * scale - 1.,
        }
    }

    pub(super) fn quantizer(index: u8) -> u16 {
        u16::from(index) + 3 * u16::from(index.saturating_sub(128))
    }

    pub(super) fn block(&self, block: &[i32; 64], weights: &[u8; 64], index: u8) -> [[u16; 8]; 8] {
        self.project(block, weights, index, |_, sample| sample)
    }

    pub(super) fn project<T: Copy>(
        &self,
        block: &[i32; 64],
        weights: &[u8; 64],
        index: u8,
        emit: impl Fn(f64, u16) -> T,
    ) -> [[T; 8]; 8] {
        let sample = |value: f64| {
            let rounded = ((value + 256.) * self.scale).round();
            emit(rounded, rounded.clamp(0., self.max) as u16)
        };
        let scale = f64::from(Self::quantizer(index));
        let coefficient = |i: usize| f64::from(block[i]) * f64::from(weights[i]) * scale * 0.125;
        if block[1..].iter().all(|&v| v == 0) {
            return [[sample(coefficient(0) * 0.125); 8]; 8];
        }
        let dequantized = std::array::from_fn(|y| std::array::from_fn(|x| coefficient(8 * y + x)));
        self.idct(dequantized).map(|row| row.map(sample))
    }

    fn idct(&self, coefficients: [[f64; 8]; 8]) -> [[f64; 8]; 8] {
        let pass = |input: [[f64; 8]; 8]| {
            self.basis.map(|row| {
                input.map(|line| row.into_iter().zip(line).map(|(c, v)| c * v).sum::<f64>())
            })
        };
        pass(pass(coefficients))
    }
}

#[cfg(test)]
mod tests {
    use super::Transform;

    #[test]
    fn all_basis_functions_keep_fractional_precision_before_rounding() {
        let t = Transform::new(12);
        for k in 0..64 {
            let mut block = [[0.; 8]; 8];
            let (v, u) = (k / 8, k % 8);
            block[v][u] = if k % 2 == 0 { 37.125 } else { -100.75 };
            let basis = |x: usize, f: usize| {
                if f == 0 {
                    1. / 2f64.sqrt()
                } else {
                    ((x as f64 + 0.5) * f as f64 * std::f64::consts::PI / 8.).cos()
                }
            };
            for (y, row) in t.idct(block).iter().enumerate() {
                for (x, sample) in row.iter().enumerate() {
                    let expected = 0.25 * block[v][u] * basis(x, u) * basis(y, v);
                    assert!((sample - expected).abs() < 1e-11);
                }
            }
        }
    }

    #[test]
    fn high_quantizer_and_extremes_do_not_wrap() {
        let mut block = [0; 64];
        let t = Transform::new(10);
        block[0] = 1;
        for (index, sample) in [(128, 528), (129, 529), (224, 576)] {
            assert_eq!(t.block(&block, &[4; 64], index), [[sample; 8]; 8]);
        }
        for (dc, sample) in [(1000000, 1023), (-1000000, 0)] {
            block[0] = dc;
            assert_eq!(t.block(&block, &[255; 64], 224), [[sample; 8]; 8]);
        }
    }
}
