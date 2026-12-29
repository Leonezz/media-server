//! ISO/IEC 14496-2 §7.4.4. The layer chooses the inverse quantiser.
//! Intra DC always uses the component's nonlinear scaler.
use super::ComponentPlane;
use crate::{
    transform::{self, MatrixScale},
    visual::{Matrices, Matrix},
};
use codec_dct::{AREA, ZIG_ZAG};
use std::num::NonZeroU8;

// Default intra matrix in raster order, not its transmission order.
#[rustfmt::skip]
const INTRA: [u8; AREA] = [
     8, 17, 18, 19, 21, 23, 25, 27,
    17, 18, 19, 21, 23, 25, 27, 28,
    20, 21, 22, 23, 24, 26, 28, 30,
    21, 22, 23, 24, 26, 28, 30, 32,
    22, 23, 24, 26, 28, 30, 32, 35,
    23, 24, 26, 28, 30, 32, 35, 38,
    25, 26, 28, 30, 32, 35, 38, 41,
    27, 28, 30, 32, 35, 38, 41, 45,
];

// ISO/IEC 14496-2 §7.4.4.1, default non-intra weights in raster order.
#[rustfmt::skip]
const INTER: [u8; AREA] = [
    16, 17, 18, 19, 20, 21, 22, 23,
    17, 18, 19, 20, 21, 22, 23, 24,
    18, 19, 20, 21, 22, 23, 24, 25,
    19, 20, 21, 22, 23, 24, 26, 27,
    20, 21, 22, 23, 25, 26, 27, 28,
    21, 22, 23, 24, 26, 27, 28, 30,
    22, 23, 24, 26, 27, 28, 30, 31,
    23, 24, 25, 27, 28, 30, 31, 33,
];

pub(super) enum Quantiser {
    Scalar,
    Matrix {
        intra: [u8; AREA],
        inter: [u8; AREA],
    },
}

fn raster(matrix: &Matrix) -> [u8; AREA] {
    let mut weights = [0; AREA];
    for (pos, weight) in ZIG_ZAG.into_iter().zip(matrix.in_scan_order()) {
        weights[pos] = weight;
    }
    weights
}

impl Quantiser {
    pub(super) fn prepare(matrices: Option<&Matrices>) -> Self {
        match matrices {
            None => Self::Scalar,
            Some(t) => Self::Matrix {
                intra: t.intra_quant_mat.as_ref().map_or(INTRA, raster),
                inter: t.nonintra_quant_mat.as_ref().map_or(INTER, raster),
            },
        }
    }

    /// Only intra blocks have a separately scaled DC. Inter DC follows
    /// the same rules as AC, including the matrix's signed level offset.
    pub(super) fn intra(&self, dc: i16, levels: &[i16; AREA], quant: NonZeroU8) -> [i16; AREA] {
        self.inverse(Some(dc), levels, quant)
    }
    pub(super) fn inter(&self, levels: &[i16; AREA], quant: NonZeroU8) -> [i16; AREA] {
        self.inverse(None, levels, quant)
    }

    fn inverse(&self, dc: Option<i16>, levels: &[i16; AREA], quant: NonZeroU8) -> [i16; AREA] {
        let mut out = [0; AREA];
        if let Some(value) = dc {
            out[0] = value;
        }
        let weights = match self {
            Self::Scalar => None,
            Self::Matrix { intra, inter } => Some(if dc.is_some() { intra } else { inter }),
        };
        let q = quant.get();
        for pos in usize::from(dc.is_some())..AREA {
            let value = levels[pos];
            if value != 0 {
                out[pos] = match weights {
                    None => scalar(value, q),
                    Some(table) => {
                        transform::weighted(value, table[pos], MatrixScale::Div16(q), dc.is_some())
                    }
                };
            }
        }
        if weights.is_some() {
            transform::mismatch(out)
        } else {
            out
        }
    }
}

fn scalar(value: i16, q: u8) -> i16 {
    let level = i64::from(value);
    let odd = i64::from((q - 1) | 1);
    transform::saturate(2 * level * i64::from(q) + level.signum() * odd)
}

pub(super) fn dc_scale(component: ComponentPlane, quant: NonZeroU8) -> i32 {
    let q = i32::from(quant.get());
    match component {
        _ if q <= 4 => 8,
        ComponentPlane::Luma if q <= 8 => 2 * q,
        ComponentPlane::Luma if q <= 24 => q + 8,
        ComponentPlane::Luma => 2 * q - 16,
        _ if q <= 24 => (q + 13) / 2,
        _ => q - 6,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::raster::{Address, FrameLayout, RowAlignment, Sampling, Scan};

    #[test]
    fn inter_dc_uses_signed_matrix_weights_and_mismatch_control() {
        let mut levels = [0; AREA];
        levels[0] = -1;
        levels[1] = 1;
        levels[2] = 2;
        let q = NonZeroU8::new(4).unwrap();
        let scalar = Quantiser::Scalar.inter(&levels, q);
        assert_eq!(&scalar[..3], &[-11, 11, 19]);
        let matrix = Quantiser::prepare(Some(&Matrices {
            intra_quant_mat: None,
            nonintra_quant_mat: None,
        }));
        let weighted = matrix.inter(&levels, q);
        assert_eq!(&weighted[..3], &[-12, 12, 22]);
        assert_eq!(weighted[63], 1);
    }

    #[test]
    fn nonlinear_dc_scaling_at_each_breakpoint() {
        for (q, y, c) in [
            (1, 8, 8),
            (4, 8, 8),
            (5, 10, 9),
            (8, 16, 10),
            (9, 17, 11),
            (24, 32, 18),
            (25, 34, 19),
            (31, 46, 25),
        ] {
            let q = NonZeroU8::new(q).unwrap();
            assert_eq!(dc_scale(ComponentPlane::Luma, q), y);
            for plane in [ComponentPlane::Cb, ComponentPlane::Cr] {
                assert_eq!(dc_scale(plane, q), c);
            }
        }
    }

    #[test]
    fn signed_ac_is_saturated_before_matrix_mismatch_control() {
        let mut levels = [0; AREA];
        levels[1..5].copy_from_slice(&[1, -1, 2047, -2048]);
        let q = NonZeroU8::new(4).unwrap();
        let scalar = Quantiser::Scalar.intra(1024, &levels, q);
        assert_eq!(&scalar[..5], &[1024, 11, -11, 2047, -2048]);
        assert_eq!(scalar[63], 0);
        let matrix = Quantiser::prepare(Some(&Matrices {
            intra_quant_mat: None,
            nonintra_quant_mat: None,
        }));
        let weighted = matrix.intra(1024, &levels, q);
        assert_eq!(&weighted[..5], &[1024, 8, -9, 2047, -2048]);
        assert_eq!(weighted[63], 1);
        let odd = NonZeroU8::new(3).unwrap();
        let scalar = Quantiser::Scalar.intra(1024, &levels, odd);
        assert_eq!(&scalar[..3], &[1024, 9, -9]);
    }

    #[test]
    fn large_ac_prediction_clips_bright_samples_instead_of_wrapping() {
        // Observed in a 64x96 interlaced I-VOP with AC prediction,
        // alternate vertical scan and q=2. Direct IDCT at x=7 gives 515.2.
        let mut levels = [0; AREA];
        levels[..6].copy_from_slice(&[127, -510, 0, -50, 0, -12]);
        let input = Quantiser::Scalar.intra(1016, &levels, NonZeroU8::new(2).unwrap());
        assert_eq!(&input[..6], &[1016, -2041, 0, -201, 0, -49]);
        let samples = transform::inverse(&input);
        assert_eq!(samples[0][7], 515);
        let mut image = FrameLayout::try_new((8, 8), RowAlignment::Macroblock, Sampling::Yuv420)
            .unwrap()
            .allocate();
        image
            .macroblock(Address {
                scan: Scan::Frame,
                row: 0,
                column: 0,
            })
            .unwrap()
            .add_block(false, 0, samples)
            .unwrap();
        assert!(
            image
                .visible_rows(ComponentPlane::Luma)
                .all(|r| r[7] == 255 && r[0] == 0)
        );
    }
}
