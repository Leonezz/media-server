//! Quantized angles select both the relative gains and the coding
//! budgets of two PVQ partitions. The latter must be bit-exact, including
//! the integer approximations to cosine and log2(tan) in RFC 6716 App. A.

use super::{CeltSymbols, RangeDecoder, Result};

#[derive(Clone, Copy)]
pub(super) struct Angle {
    pub q14: i32,
    pub inverted: bool,
    pub gains: [f32; 2],
    delta: i32,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Split {
    Frequency,
    Time,
    Stereo,
    Intensity,
}

fn levels(n: i32, budget: i32, log_bins: i32, stereo: bool) -> u32 {
    let pair = stereo && n == 2;
    let freedom = 2 * n - 1 - i32::from(pair);
    let offset = (log_bins >> 1) - if pair { 16 } else { 4 };
    let precision = ((budget + offset * freedom) / freedom)
        .min(budget - log_bins - 32)
        .min(64);
    if precision < 4 {
        return 1;
    }
    const POW: [u32; 8] = [16384, 17866, 19483, 21247, 23170, 25267, 27554, 30048];
    let approx = POW[(precision % 8) as usize] >> (14 - precision / 8);
    (approx + 1) & !1
}

fn triangular(rd: &mut RangeDecoder<'_>, steps: u32) -> Result<u32> {
    // Inverse CDF of the integer triangle 1,2,...,m,...,2,1.
    let m = 1 + steps / 2;
    let total = m * m;
    let symbol = rd.decode(total)?;
    let reverse = symbol >= m * (m + 1) / 2;
    let rank = if reverse { total - 1 - symbol } else { symbol };
    let i = ((8 * rank + 1).isqrt() - 1) / 2;
    let size = i + 1;
    let edge = i * size / 2;
    let low = if reverse { total - size - edge } else { edge };
    let index = if reverse { steps - i } else { i };
    rd.update_value(low, low + size, total, index as i32)?;
    Ok(index)
}

fn stereo_step(rd: &mut RangeDecoder<'_>, steps: u32) -> Result<u32> {
    let low_mass = 3 * (steps / 2 + 1);
    let total = low_mass + steps / 2;
    let symbol = rd.decode(total)?;
    if symbol < low_mass {
        let i = symbol / 3;
        rd.update_value(i * 3, i * 3 + 3, total, i as i32)?;
        Ok(i)
    } else {
        let index = steps / 2 + 1 + symbol - low_mass;
        rd.update_value(symbol, symbol + 1, total, index as i32)?;
        Ok(index)
    }
}

fn mul(a: i32, b: i32) -> i32 {
    (a * b + 16384) >> 15
}

fn cosine(angle: i32) -> i32 {
    let square = (angle * angle + 4096) >> 13;
    let cubic = 8277 + mul(-626, square);
    let slope = mul(cubic, square) - 7651;
    32768 - square + mul(slope, square)
}

fn log_gain(q15: i32) -> i32 {
    let power = q15.ilog2();
    let mantissa = q15 << (14 - power);
    let correction = mul(mantissa, 7932 + mul(-2597, mantissa));
    power as i32 * 2048 + correction
}

impl Angle {
    pub fn read(
        rd: &mut RangeDecoder<'_>,
        split: Split,
        n: usize,
        budget: i32,
        log_bins: i32,
        available: i32,
    ) -> Result<Self> {
        let stereo = matches!(split, Split::Stereo | Split::Intensity);
        let steps = match split {
            Split::Intensity => 1,
            _ => levels(n as i32, budget, log_bins, stereo),
        };
        let mut inverted = false;
        let index = if steps == 1 {
            if stereo && budget.min(available) > 16 {
                rd.field(CeltSymbols::F.invert_side);
                inverted = rd.bit_logp(2)?;
            }
            0
        } else {
            rd.field(if stereo {
                CeltSymbols::F.stereo_angle_index
            } else {
                CeltSymbols::F.partition_angle_index
            });
            match split {
                Split::Stereo if n > 2 => stereo_step(rd, steps)?,
                Split::Frequency => triangular(rd, steps)?,
                _ => rd.uint(steps + 1)?,
            }
        };
        let q14 = (index * 16384 / steps) as i32;
        let (mid, side, delta) = match q14 {
            0 => (32767, 0, -16384),
            16384 => (0, 32767, 16384),
            _ => {
                let a = cosine(q14);
                let b = cosine(16384 - q14);
                let tilt = log_gain(b) - log_gain(a);
                (a, b, mul(128 * (n as i32 - 1), tilt))
            }
        };
        Ok(Self {
            q14,
            inverted,
            gains: [mid as f32 / 32768., side as f32 / 32768.],
            delta,
        })
    }

    pub fn budgets(self, bits: i32, time_split: Option<(usize, i32)>) -> [i32; 2] {
        let mut adjust = self.delta;
        if let Some((n, lm)) = time_split
            && self.q14 > 0
            && self.q14 < 16384
        {
            if self.q14 > 8192 {
                adjust -= adjust >> (4 - lm);
            } else {
                adjust = (adjust + ((n as i32 * 8) >> (5 - lm))).min(0);
            }
        }
        let first = ((bits - adjust) / 2).min(bits).max(0);
        [first, bits - first]
    }
}
