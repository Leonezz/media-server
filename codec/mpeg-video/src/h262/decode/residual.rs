//! H.262 §§7.2.1–7.5. Keep the exact integer stages separately
//! observable. All frequency-domain arrays below are in raster order.
use std::{fmt, num::NonZeroU8};

use codec_dct::{AREA, SIDE, ZIG_ZAG};

use super::{Plane, Quantisers, quant::Weights};
use crate::{
    VideoError, VideoResult,
    error::{invalid, unsupported},
    h262::{
        PictureCoding,
        block::{Block, Level, RESERVED_LEVEL},
    },
};

// Figure 7-3, scan index to raster location.
const ALTERNATE: [usize; AREA] = [
    0, 8, 16, 24, 1, 9, 2, 10, 17, 25, 32, 40, 48, 56, 57, 49, 41, 33, 26, 18, 3, 11, 4, 12, 19,
    27, 34, 42, 50, 58, 35, 43, 51, 59, 20, 28, 5, 13, 6, 14, 21, 29, 36, 44, 52, 60, 37, 45, 53,
    61, 22, 30, 7, 15, 23, 31, 38, 46, 54, 62, 39, 47, 55, 63,
];
// Table 7-6. Entry zero is forbidden in the slice grammar.
const NON_LINEAR: [u8; 32] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 14, 16, 18, 20, 22, 24, 28, 32, 36, 40, 44, 48, 52, 56, 64,
    72, 80, 88, 96, 104, 112,
];
const DC_MAX_PRECISION: u8 = 3;
const DC_MIDPOINT: i16 = 128;
const COEFF_MAX: i32 = 2047;
const COEFF_MIN: i32 = -2048;
const QUANTISER_DIVISOR: i32 = 32;

pub(super) struct Predictors {
    reset: i16,
    last: [i16; 3],
    multiplier: u8,
}

impl Predictors {
    pub(super) fn try_new(precision: u8) -> VideoResult<Self> {
        if precision > DC_MAX_PRECISION {
            return Err(invalid("intra_dc_precision", precision));
        }
        let reset = DC_MIDPOINT << precision;
        Ok(Self {
            reset,
            last: [reset; 3],
            multiplier: 1 << (DC_MAX_PRECISION - precision),
        })
    }

    pub(super) fn reset(&mut self) {
        self.last = [self.reset; 3];
    }

    pub(super) fn recover<'a>(
        &mut self,
        block: &Block,
        index: u8,
        coding: &PictureCoding,
        scale: NonZeroU8,
        tables: &'a Quantisers,
    ) -> VideoResult<Residual<'a>> {
        let plane = Plane::for_block(index);
        let mut quantised = [0; AREA];
        let dc_multiplier = if let Some(dc) = block.dc() {
            let last = &mut self.last[plane as usize];
            let next = *last + dc.delta();
            if !(0..2 * self.reset).contains(&next) {
                return Err(VideoError::DcPrediction {
                    value: next,
                    precision: coding.intra_dc_precision,
                });
            }
            *last = next;
            quantised[0] = next;
            Some(self.multiplier)
        } else {
            None
        };
        let scan = if coding.alternate_scan {
            &ALTERNATE
        } else {
            &ZIG_ZAG
        };
        let mut pos = usize::from(dc_multiplier.is_some());
        for symbol in block.coefficients() {
            pos += usize::from(symbol.run());
            let Level::Value(level) = symbol.level() else {
                return Err(unsupported(
                    "dct_escape_code",
                    RESERVED_LEVEL.unsigned_abs(),
                ));
            };
            // Block's private representation already bounds the scan (§7.2.2).
            quantised[scan[pos]] = level.get();
            pos += 1;
        }
        let scale = if coding.q_scale_type {
            NON_LINEAR[usize::from(scale.get())]
        } else {
            2 * scale.get()
        };
        Ok(Residual {
            index,
            quantised,
            dc_multiplier,
            scale,
            weights: tables.weights(plane, dc_multiplier.is_some()),
        })
    }
}

/// One coded block. Intra blocks include the predicted DC term. Inter
/// blocks carry a signed residual to be added to the prediction.
pub struct Residual<'a> {
    index: u8,
    quantised: [i16; AREA],
    dc_multiplier: Option<u8>,
    scale: u8,
    weights: &'a Weights,
}

impl fmt::Debug for Residual<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Residual")
            .field("index", &self.index)
            .field("scale", &self.scale)
            .field("dc_multiplier", &self.dc_multiplier)
            .finish_non_exhaustive()
    }
}

impl Residual<'_> {
    pub fn index(&self) -> u8 {
        self.index
    }
    pub fn plane(&self) -> Plane {
        Plane::for_block(self.index)
    }
    pub fn quantised(&self) -> &[i16; AREA] {
        &self.quantised
    }
    pub fn scale(&self) -> u8 {
        self.scale
    }
    pub fn weights(&self) -> &[u8; AREA] {
        self.weights
    }
    pub fn dc_multiplier(&self) -> Option<u8> {
        self.dc_multiplier
    }

    /// Saturated inverse quantisation before mismatch control (§7.4.3).
    pub fn dequantised(&self) -> [i16; AREA] {
        std::array::from_fn(|pos| {
            let q = i32::from(self.quantised[pos]);
            if q == 0 {
                return 0;
            }
            if let Some(multiplier) = self.dc_multiplier
                && pos == 0
            {
                return (q * i32::from(multiplier)) as i16;
            }
            let offset = if self.dc_multiplier.is_some() {
                0
            } else {
                q.signum()
            };
            // The largest product is 4095 × 255 × 112. The signed
            // division must truncate towards zero even for negative AC.
            let value = (2 * q + offset) * i32::from(self.weights[pos]) * i32::from(self.scale)
                / QUANTISER_DIVISOR;
            value.clamp(COEFF_MIN, COEFF_MAX) as i16
        })
    }

    /// The sum must be odd before applying the inverse transform (§7.4.4).
    pub fn transform_input(&self) -> [i16; AREA] {
        let mut coefficients = self.dequantised();
        if coefficients.iter().map(|&v| i32::from(v)).sum::<i32>() & 1 == 0 {
            coefficients[AREA - 1] ^= 1;
        }
        coefficients
    }

    /// Annex A rounds half-integers away from zero. Values are signed
    /// without any sample-domain saturation or level shift.
    pub fn samples(&self) -> [[i16; SIDE]; SIDE] {
        let coefficients = self.transform_input();
        let frequencies =
            std::array::from_fn(|y| std::array::from_fn(|x| f64::from(coefficients[y * SIDE + x])));
        codec_dct::inverse(frequencies).map(|row| row.map(|v| v.round() as i16))
    }
}
