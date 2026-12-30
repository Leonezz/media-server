//! Low-delay 2-1-2 diffuse path. Each complex QMF band has its own
//! delay and real all-pass filter. The energy controller always uses the
//! 23-band grid, independently of the mixing matrix resolution.
use super::{
    bands,
    qmf::{Row, SILENCE},
};
use crate::decode::mps::{AllPass, Power};
use crate::mpeg4_configuration::eld_specific_config::{Decorrelation, SpatialResolution};
use num::complex::Complex64 as C;

/// Recovered from independent FDK-AAC 2.0.3 low-delay impulse responses
/// (2-1-2, decorrelation seed 2), before the energy controller. After
/// removing the initial delay, solve H(z) reverse(B)(z) = B(z) for the
/// numerator with last coefficient 1. The other taps are exact Q14.
const fn q14<const N: usize>(v: [i16; N]) -> [f64; N] {
    let mut taps = [0.; N];
    let mut i = 0;
    while i < N {
        taps[i] = v[i] as f64 / 16384.;
        i += 1;
    }
    taps
}

const LONG: &[f64] = &q14([
    5498, 41, -2576, 4600, -3183, 6292, -6692, -2868, 9109, -8087, 930, -1078, 5536, 3743, -11510,
]);
const MEDIUM: &[f64] = &q14([-7576, 3836, 8460, -415, -4704, 251]);
const SHORT: &[f64] = &q14([4044, 341, -6387]);

#[derive(Clone)]
pub(super) struct Decorrelator {
    filters: Vec<AllPass<7, 15>>,
    power: [Power; 23],
}

impl Decorrelator {
    pub(super) fn new(width: usize) -> Self {
        Self {
            filters: vec![AllPass::default(); width],
            power: [Power::default(); 23],
        }
    }

    pub(super) fn apply(&mut self, input: &Row, mode: Decorrelation) -> Row {
        let (low, mid) = match mode {
            Decorrelation::Mode0 => (14, 23),
            Decorrelation::Mode1 => (49, 64),
            Decorrelation::Mode2 => (14, 64),
        };
        let mut output = SILENCE;
        for (index, filter) in self.filters.iter_mut().enumerate() {
            let (delay, taps) = if index < low {
                (7, LONG)
            } else if index < mid {
                (2, MEDIUM)
            } else {
                (1, SHORT)
            };
            output[index] = filter.apply(input[index], delay, taps);
        }
        let grid = bands(SpatialResolution::Bands23, self.filters.len());
        for (power, range) in self.power.iter_mut().zip(grid) {
            let energy =
                |samples: &[C]| samples[range.clone()].iter().map(C::norm_sqr).sum::<f64>();
            let gain = power.gain(energy(input), energy(&output), 0.);
            for sample in &mut output[range] {
                *sample *= gain;
            }
        }
        output
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn impulse_uses_the_selected_crossover_and_energy_control_in_both_banks() {
        // FDK-AAC 2.0.3 DECORR_LD, seed 2. A real impulse of 2^25
        // in every band, normalized by the input amplitude.
        for width in [32, 64] {
            for mode in [
                Decorrelation::Mode0,
                Decorrelation::Mode1,
                Decorrelation::Mode2,
            ] {
                let mut decor = Decorrelator::new(width);
                let mut row = SILENCE;
                row[..width].fill(C::new(1., 0.));
                let mut signal = Vec::new();
                for _ in 0..24 {
                    signal.push(decor.apply(&row, mode));
                    row = SILENCE;
                }
                // Mode 1 splits a single energy group at band 49, so its
                // two filters share a gain that differs from either alone.
                for (slot, low, mid, high, split_low, split_high) in [
                    (1, 0., 0., 0.493652, 0., 0.),
                    (2, 0., -0.653160, 0.234067, 0., -0.674581),
                    (7, 0.373872, 0.015212, -0.105323, 0.335571, 0.0152123),
                    (12, 0.204465, -0.107905, 0.027248, 0.159658, -0.109295),
                    (23, 0.033978, -0.005257, -0.000471, 0.0577402, -0.00491548),
                ] {
                    let band = |k: usize, want: f64| {
                        let output: C = signal[slot][k];
                        assert!(
                            (output.re - want).abs() < 0.00006,
                            "{mode:?} {slot} {k}: {output} vs {want}"
                        );
                        assert_eq!(output.im, 0.);
                    };
                    band(0, low);
                    match mode {
                        Decorrelation::Mode0 => {
                            band(13, low);
                            band(14, mid);
                            band(22, mid);
                            band(23, high);
                        }
                        Decorrelation::Mode1 => {
                            band(31, low);
                            if width == 64 {
                                band(48, split_low);
                                band(49, split_high);
                            }
                        }
                        Decorrelation::Mode2 => {
                            band(13, low);
                            band(14, mid);
                            band(width - 1, mid);
                        }
                    }
                    assert!(signal[slot][width..].iter().all(|x| *x == C::default()));
                }
            }
        }
    }
}
