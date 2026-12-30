//! Harmonic transposition of one twelve-row, double-resolution QMF
//! window (ISO/IEC 23003-3:2020 §7.5.4.1 and Table 119).
use super::{CENTER, Row, WINDOW};
use num::complex::Complex64 as C;
use std::f64::consts::{FRAC_1_SQRT_2, FRAC_PI_2, PI};

#[derive(Clone, Copy)]
pub(super) enum Order {
    Second,
    Third,
    Fourth,
}

impl Order {
    fn factor(self) -> usize {
        match self {
            Self::Second => 2,
            Self::Third => 3,
            Self::Fourth => 4,
        }
    }

    // A product of T such factors adds phases and takes the geometric
    // mean of magnitudes. Never divide by a silent coefficient.
    fn partial(self, z: C) -> C {
        let power = z.norm_sqr();
        if power == 0. {
            return C::default();
        }
        let divisor = match self {
            Self::Second => power.sqrt().sqrt(),
            Self::Third => power.cbrt(),
            Self::Fourth => {
                let r = power.sqrt();
                r / r.sqrt().sqrt()
            }
        };
        z / divisor
    }
}

type Window = [Row; WINDOW];

// Offsets are measured in half slots. Third-order products need both
// the integral and interpolated values of the same analysis subband.
fn sample(block: &Window, band: usize, half_slot: usize) -> C {
    let i = half_slot / 2;
    let a = block[i][band];
    if half_slot.is_multiple_of(2) {
        return a;
    }
    let h = C::from_polar(0.56342741195967, FRAC_PI_2 * (band as f64 + 0.5));
    a * h + block[i + 1][band] * h.conj()
}

/// A possible cross product between two analysis bands spaced one
/// signalled pitch apart. Locations are fixed within an AU, selection
/// of the strongest pair is local to a window.
#[derive(Clone, Copy)]
struct Pair {
    low: usize,
    high: usize,
    weight: usize,
    delays: (usize, usize),
    rotation: C,
}

impl Pair {
    fn new(order: Order, band: usize, weight: usize, pitch: usize, units: usize) -> Option<Self> {
        let factor = order.factor();
        // Round the two centres down independently, retaining fractional
        // pitch until after the addition for the upper band.
        let raw = ((2 * band + 1) * units).checked_sub(weight * pitch)?;
        let low = raw / (factor * units);
        let high = (raw + factor * pitch) / (factor * units);
        if high >= super::qmf::BANDS {
            return None;
        }
        let delays = match (order, weight) {
            (Order::Second, 1) | (Order::Fourth, 2) => (0, 2),
            (Order::Third, 1) => (0, 3),
            (Order::Third, 2) => (3, 0),
            (Order::Fourth, 1) => (0, 4),
            (Order::Fourth, 3) => (4, 0),
            _ => return None,
        };
        let phase = FRAC_PI_2 * (pitch * weight * (factor - weight)) as f64
            / (units * factor) as f64
            * (delays.1 as f64 - delays.0 as f64);
        Some(Self {
            low,
            high,
            weight,
            delays,
            rotation: C::from_polar(1., phase),
        })
    }
}

/// One target subband. The direct term uses the centre phase repeatedly
/// and the phase of the decimated sample once.
pub(super) struct Bin {
    order: Order,
    target: usize,
    source: usize,
    gain: C,
    pairs: [Option<Pair>; 3],
}

impl Bin {
    pub(super) fn new(order: Order, target: usize, pitch: usize, units: usize) -> Self {
        let factor = order.factor();
        let source = 2 * target / factor;
        let amplitude = match order {
            Order::Second => 1.,
            Order::Third => FRAC_1_SQRT_2,
            Order::Fourth => 2.,
        };
        let gain = C::from_polar(amplitude / 3., -PI * 385. / 128. * (target as f64 + 0.5));
        let mut pairs = [None; 3];
        if pitch >= units {
            for weight in 1..factor {
                pairs[weight - 1] = Pair::new(order, target, weight, pitch, units);
            }
        }
        Self {
            order,
            target,
            source,
            gain,
            pairs,
        }
    }

    pub(super) fn add(&self, block: &Window, dest: &mut [Row]) {
        let n = self.source;
        let center = self.order.partial(block[CENTER][n]);
        let partial = |band, time| self.order.partial(sample(block, band, time));
        match self.order {
            Order::Second => {
                for i in 1..11 {
                    dest[i][self.target] += self.gain * center * self.order.partial(block[i][n]);
                }
            }
            Order::Third => {
                let interpolate = self.target % 3 == 1;
                let a = center * center;
                let b = if interpolate {
                    let other = self.order.partial(block[CENTER][n + 1]);
                    other * other
                } else {
                    a
                };
                for (i, row) in dest.iter_mut().enumerate().take(10).skip(2) {
                    let t = i * 3 - CENTER;
                    let y = if interpolate {
                        a * partial(n + 1, t) + b * partial(n, t)
                    } else {
                        2. * a * partial(n, t)
                    };
                    row[self.target] += self.gain * y;
                }
            }
            Order::Fourth => {
                let other = if self.target.is_multiple_of(2) {
                    n - 1
                } else {
                    n + 1
                };
                let gain = self.gain * center * center * center;
                for i in 3..9 {
                    dest[i][self.target] += gain * self.order.partial(block[2 * i - CENTER][other]);
                }
            }
        }
        self.cross(block, dest);
    }

    fn cross(&self, block: &Window, dest: &mut [Row]) {
        let center = &block[CENTER];
        let mut score = center[self.source].norm_sqr();
        let mut choice = None;
        for pair in self.pairs.iter().flatten() {
            let lower = center[pair.low]
                .norm_sqr()
                .min(center[pair.high].norm_sqr());
            if lower > score {
                score = lower;
                choice = Some(pair);
            }
        }
        let Some(pair) = choice else { return };
        let factor = self.order.factor();
        // The third order combines two terms. FDK AAC 2.0.3 and libxaac
        // both apply the same multiplicity to its pitch contribution.
        let multiplicity = if matches!(self.order, Order::Third) {
            2.
        } else {
            1.
        };
        let gain = self.gain * ((7 - factor) as f64 * multiplicity);
        for (step, rotation) in [(0, C::new(1., 0.)), (1, pair.rotation)] {
            let term = |band, delay| {
                self.order
                    .partial(sample(block, band, 2 * CENTER - step * delay))
            };
            let a = term(pair.low, pair.delays.0);
            let b = term(pair.high, pair.delays.1);
            dest[CENTER - step][self.target] += gain
                * rotation
                * a.powu((factor - pair.weight) as u32)
                * b.powu(pair.weight as u32);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::qmf::SILENCE;

    #[test]
    fn fractional_pitch_selects_each_weight_and_rotates_the_early_product() {
        // Only the selected pair is nonzero. The direct term vanishes.
        // Independent polar calculation with pitch 46/12, magnitudes
        // raised to (T-t)/T and t/T and the two signed phase delays.
        for (order, k, lo, hi, re, im) in [
            (Order::Second, 20, 18, 22, -3.677773322728, -0.602388807597),
            (Order::Third, 31, 19, 23, 3.47849109314, -0.165977883517),
            (Order::Third, 31, 18, 22, 2.678178372825, 1.590383525326),
            (Order::Fourth, 40, 19, 23, -4.025056222866, 1.647347741926),
            (Order::Fourth, 40, 18, 22, 1.478626828635, -4.220623496788),
            (Order::Fourth, 40, 17, 21, -3.656362092475, -2.378724466759),
        ] {
            let mut block = [SILENCE; WINDOW];
            for (i, row) in block.iter_mut().enumerate() {
                row[lo] = C::new(i as f64 - 4., 1.);
                row[hi] = C::new(4. - i as f64, 2.);
            }
            let mut output = [SILENCE; WINDOW];
            Bin::new(order, k, 46, 12).add(&block, &mut output);
            assert!((output[CENTER - 1][k] - C::new(re, im)).norm() < 1e-10);
            output.fill(SILENCE);
            Bin::new(order, k, 11, 12).add(&block, &mut output);
            assert_eq!(output, [SILENCE; WINDOW]);
        }
    }
}
