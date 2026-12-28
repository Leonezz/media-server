//! Reference precision, separable inverse transform. Retain the fractional
//! part of every dequantized coefficient through both passes (RDD 36 7.3–5).

pub(super) struct Transform {
    scale: f64,
    max: f64,
}

impl Transform {
    pub(super) fn new(depth: u8) -> Self {
        let scale = f64::from(1u16 << (depth - 9));
        // Use the complete component range allowed by 7.5.1. The caller
        // may need to inspect excursions beyond the nominal video levels.
        Self {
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
        codec_dct::inverse(dequantized).map(|row| row.map(sample))
    }
}

#[cfg(test)]
mod tests {
    use super::Transform;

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
