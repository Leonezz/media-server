//! E.2.4.4: one vector index or six scalar codewords per nonempty bin.
use wire_codec::{BitCursor, WireSchema};

use super::{GaqGain, vectors::BOOKS};
use crate::Ac3Error;

const Q15: f64 = 1. / 32768.;

// Table E.2.2, HEBAP 8 through 19.
const WIDTH: [u32; 12] = [3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 14, 16];

// Table E.2.6. For each gain store (a, b when negative) in Q15.
// The nonnegative offset for gains 2 and 4 is exactly 1 / gain.
const UNITY: [i16; 12] = [4681, 2185, 1057, 520, 258, 129, 64, 32, 16, 8, 2, 0];
const TWICE: [(i16, i16); 9] = [
    (-10923, -5461),
    (-14043, -11703),
    (-15292, -14199),
    (-15855, -15327),
    (-16124, -15864),
    (-16255, -16126),
    (-16320, -16255),
    (-16352, -16320),
    (-16368, -16352),
];
const FOURFOLD: [(i16, i16); 9] = [
    (-4681, -1170),
    (-6554, -4915),
    (-7399, -6606),
    (-7802, -7412),
    (-7998, -7805),
    (-8096, -7999),
    (-8144, -8096),
    (-8168, -8144),
    (-8180, -8168),
];

#[derive(WireSchema)]
#[wire(id = "aht_vector", spec = media_standards::ETSI_TS_102_366_V141, syntax = "Annex E.1.2.4", semantics = "Annex E.2.4.4.1")]
struct Vector {
    /// Six-dimensional codeword in the book selected by HEBAP.
    #[wire(table = "Table E.2.2")]
    vq_index: u16,
}

#[derive(WireSchema)]
#[wire(id = "aht_scalar", spec = media_standards::ETSI_TS_102_366_V141, syntax = "Annex E.1.2.4", semantics = "Annex E.2.4.4.2")]
#[wire_scope(component, doc = "AHT coefficient before the six-point inverse DCT.")]
struct Scalar {
    /// Signed fractional word or escape tag at gain two or four.
    #[wire(table = "Table E.2.5")]
    mantissa: i16,
    /// Additional signed word selected by an escape tag.
    #[wire(table = "Table E.2.5")]
    large_mantissa: Option<i16>,
}

impl Scalar {
    fn read(b: &mut impl BitCursor, width: u32, gain: GaqGain) -> Result<Self, Ac3Error> {
        let small_bits = width - gain.shift();
        let mantissa = b.signed_bits(Self::F.mantissa, small_bits)? as i16;
        let large_mantissa = if gain != GaqGain::One && mantissa == -(1 << (small_bits - 1)) {
            Some(b.signed_bits(Self::F.large_mantissa, width + gain.shift() - 2)? as i16)
        } else {
            None
        };
        Ok(Self {
            mantissa,
            large_mantissa,
        })
    }

    fn value(self, index: usize, gain: GaqGain) -> f64 {
        let width = WIDTH[index];
        let fractional = |word: i16, bits: u32| f64::from(word) / f64::from(1u32 << (bits - 1));
        if let Some(large) = self.large_mantissa {
            let (a, negative) = match gain {
                GaqGain::Two => TWICE[index],
                GaqGain::Four => FOURFOLD[index],
                GaqGain::One => unreachable!("unit gain has no escape code"),
            };
            let b = if large < 0 {
                f64::from(negative) * Q15
            } else {
                1. / f64::from(gain.factor())
            };
            fractional(large, width + gain.shift() - 2) * (1. + f64::from(a) * Q15) + b
        } else {
            let x = fractional(self.mantissa, width);
            if gain == GaqGain::One {
                x * (1. + f64::from(UNITY[index]) * Q15)
            } else {
                x
            }
        }
    }
}

pub(super) fn read(b: &mut impl BitCursor, hebap: u8, gain: GaqGain) -> Result<[f64; 6], Ac3Error> {
    if hebap < 8 {
        let book = BOOKS[usize::from(hebap - 1)];
        let vector = Vector {
            vq_index: b.u16_bits(Vector::F.vq_index, book.len().ilog2())?,
        };
        return Ok(book[usize::from(vector.vq_index)].map(|v| f64::from(v) * Q15));
    }
    let index = usize::from(hebap - 8);
    let mut coefficients = [0.; 6];
    for (i, value) in coefficients.iter_mut().enumerate() {
        let code = b.scope_indexed(Scalar::F.component, i as u32, |b| {
            Scalar::read(b, WIDTH[index], gain)
        })?;
        *value = code.value(index, gain);
    }
    Ok(coefficients)
}
