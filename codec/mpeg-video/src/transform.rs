//! Integer reconstruction shared by H.262 and ordinary 8-bit MPEG-4
//! Visual. Each codec supplies its own scale, weights, prediction and
//! decision to apply mismatch control. The real IDCT lives in codec-dct.
use codec_dct::{AREA, SIDE};

// H.262 Figure 7-3 and ISO/IEC 14496-2 §7.4.2, scan to raster position.
pub(crate) const ALTERNATE_VERTICAL: [usize; AREA] = [
    0, 8, 16, 24, 1, 9, 2, 10, 17, 25, 32, 40, 48, 56, 57, 49, 41, 33, 26, 18, 3, 11, 4, 12, 19,
    27, 34, 42, 50, 58, 35, 43, 51, 59, 20, 28, 5, 13, 6, 14, 21, 29, 36, 44, 52, 60, 37, 45, 53,
    61, 22, 30, 7, 15, 23, 31, 38, 46, 54, 62, 39, 47, 55, 63,
];

const COEFF_MAX: i64 = 2047;
const COEFF_MIN: i64 = -2048;

pub(crate) fn saturate(value: i64) -> i16 {
    value.clamp(COEFF_MIN, COEFF_MAX) as i16
}

/// The scale factors in the two matrix quantisation equations have
/// different units. Keep the choice at the coding standard boundary.
#[derive(Clone, Copy)]
pub(crate) enum MatrixScale {
    Div32(u8),
    Div16(u8),
}

/// Matrix inverse quantisation for AC and non-intra DC. Keep predicted
/// levels wide through the product and truncate towards zero only once.
pub(crate) fn weighted(level: i16, weight: u8, scale: MatrixScale, intra: bool) -> i16 {
    let (scale, divisor) = match scale {
        MatrixScale::Div32(s) => (s, 32),
        MatrixScale::Div16(s) => (s, 16),
    };
    let q = i64::from(level);
    let offset = if intra { 0 } else { q.signum() };
    saturate((2 * q + offset) * i64::from(weight) * i64::from(scale) / divisor)
}

/// Force an odd sum after saturation, changing only the final LSB.
pub(crate) fn mismatch(mut coefficients: [i16; AREA]) -> [i16; AREA] {
    if coefficients.iter().map(|&v| i32::from(v)).sum::<i32>() & 1 == 0 {
        coefficients[AREA - 1] ^= 1;
    }
    coefficients
}

pub(crate) fn inverse(coefficients: &[i16; AREA]) -> [[i16; SIDE]; SIDE] {
    let frequencies =
        std::array::from_fn(|y| std::array::from_fn(|x| f64::from(coefficients[y * SIDE + x])));
    codec_dct::inverse(frequencies).map(|row| row.map(|v| v.round() as i16))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn five_bit_matrix_quant_uses_sixteenths() {
        for quant in 1u8..=31 {
            for level in [-13i16, -1, 0, 1, 13] {
                let expected = (2 * level + level.signum()) * 17 * i16::from(quant) / 16;
                assert_eq!(
                    weighted(level, 17, MatrixScale::Div16(quant), false),
                    expected
                );
            }
        }
    }

    #[test]
    fn weighted_levels_keep_signed_rounding_and_saturate_after_wide_products() {
        for (level, weight, scale, intra, expected) in [
            (-1, 17, 3, true, -3),
            (-1, 17, 3, false, -4),
            (1, 17, 3, false, 4),
            (0, 255, 112, false, 0),
            (i16::MAX, 255, 255, false, 2047),
            (i16::MIN, 255, 255, true, -2048),
        ] {
            assert_eq!(
                weighted(level, weight, MatrixScale::Div32(scale), intra),
                expected
            );
        }
    }
}
