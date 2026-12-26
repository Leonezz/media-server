//! §§4.6.18.4, 4.6.19. Complex analysis and synthesis quadrature mirror banks.
//! The modulation matrices factor into a positive-sign FFT and two
//! rotations. The LC inverse transform uses the same FFT.

use std::{f64::consts::PI, sync::OnceLock};

use num::complex::Complex64 as C;

use super::{super::filterbank::Fourier, tables::prototype};

pub(super) type Row = [C; 64];
pub(super) const SILENCE: Row = [C::new(0., 0.); 64];

mod cldfb;

/// Ordinary SBR carries six generated rows over a frame boundary. ELD
/// needs only the two low-band predictor rows and uses different filters.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Bank {
    Standard,
    LowDelay,
}

impl Bank {
    pub(super) const fn history(self) -> usize {
        match self {
            Self::Standard => 8,
            Self::LowDelay => 2,
        }
    }
}

struct Plan {
    window: Vec<f64>,
    fft: Fourier,
    rotate: Vec<C>,
    analysis: Vec<C>,
    synthesis: Vec<C>,
}

impl Plan {
    fn new(size: usize, bank: Bank) -> Self {
        let unit = PI / size as f64;
        let n = size / 2;
        let (analysis_phase, synthesis_phase, window) = match bank {
            Bank::Standard => (
                -0.5 * unit,
                -255. * PI / 128.,
                (0..n * 10).map(|i| prototype(i * (64 / n))).collect(),
            ),
            Bank::LowDelay => {
                // The delay line holds each slot in reverse order in the
                // analysis bank. Factor the half-bin offsets out of the FFT.
                let bands = n as f64;
                (
                    (1. - 3. * bands) * unit,
                    (1. - bands) * unit,
                    cldfb::window(n),
                )
            }
        };
        Self {
            window,
            fft: Fourier::new(size),
            rotate: (0..size)
                .map(|n| C::from_polar(1., n as f64 * unit))
                .collect(),
            analysis: (0..32)
                .map(|k| C::from_polar(2., analysis_phase * (k as f64 + 0.5)))
                .collect(),
            synthesis: (0..size / 2)
                .map(|k| C::from_polar(1. / 64., synthesis_phase * (k as f64 + 0.5)))
                .collect(),
        }
    }

    fn bank(size: usize, bank: Bank) -> &'static Self {
        static SMALL: OnceLock<Plan> = OnceLock::new();
        static LARGE: OnceLock<Plan> = OnceLock::new();
        static LD_SMALL: OnceLock<Plan> = OnceLock::new();
        static LD_LARGE: OnceLock<Plan> = OnceLock::new();
        let plan = match (bank, size) {
            (Bank::Standard, 64) => &SMALL,
            (Bank::Standard, _) => &LARGE,
            (Bank::LowDelay, 64) => &LD_SMALL,
            (Bank::LowDelay, _) => &LD_LARGE,
        };
        plan.get_or_init(|| Self::new(size, bank))
    }
}

#[derive(Clone)]
pub(super) struct Analysis {
    samples: Vec<f64>,
    delayed: Vec<Row>,
}

impl Default for Analysis {
    fn default() -> Self {
        Self {
            samples: vec![0.; 320],
            delayed: vec![SILENCE; 8],
        }
    }
}

impl Analysis {
    /// The predictor and overlap rows precede this block. Retain the low
    /// bands selected by the header active when the samples were decoded.
    pub fn split(
        &mut self,
        pcm: &[f32],
        channels: usize,
        channel: usize,
        kx: usize,
        bank: Bank,
    ) -> Vec<Row> {
        let plan = Plan::bank(64, bank);
        let history = bank.history();
        let mut rows = Vec::with_capacity(history + pcm.len() / (32 * channels));
        rows.extend_from_slice(&self.delayed[self.delayed.len() - history..]);
        let x = &mut self.samples;
        for next in pcm.chunks_exact(32 * channels) {
            x.copy_within(..288, 32);
            for i in 0..32 {
                x[31 - i] = 32768. * f64::from(next[i * channels + channel]);
            }
            let mut input = SILENCE;
            for (i, sample) in input.iter_mut().enumerate() {
                let mut sum = 0.;
                for j in (i..320).step_by(64) {
                    sum += x[j] * plan.window[j];
                }
                *sample = plan.rotate[i] * sum;
            }
            let mut bins = SILENCE;
            plan.fft.run(&input, &mut bins);
            let mut low = SILENCE;
            for k in 0..kx {
                low[k] = bins[k] * plan.analysis[k];
            }
            rows.push(low);
        }
        self.delayed.truncate(history);
        self.delayed.copy_from_slice(&rows[rows.len() - history..]);
        rows
    }
}

#[derive(Default, Clone)]
pub(super) struct Synthesis {
    history: Vec<f64>,
}

impl Synthesis {
    pub fn join(&mut self, rows: &[Row], double: bool, bank: Bank) -> Vec<f32> {
        let n = if double { 64 } else { 32 };
        let size = 2 * n;
        let plan = Plan::bank(size, bank);
        let mut output = Vec::with_capacity(n * rows.len());
        let v = &mut self.history;
        v.resize(size * 10, 0.);
        let mut input = [C::new(0., 0.); 128];
        let mut bins = input;
        for row in rows {
            v.copy_within(..9 * size, size);
            for k in 0..n {
                input[k] = row[k] * plan.synthesis[k];
            }
            plan.fft.run(&input[..size], &mut bins[..size]);
            for i in 0..size {
                v[i] = (bins[i] * plan.rotate[i]).re;
            }
            for k in 0..n {
                let mut sum = 0.;
                for part in 0..10 {
                    let pos = part * size + (part & 1) * n + k;
                    sum += v[pos] * plan.window[part * n + k];
                }
                output.push((sum / 32768.) as f32);
            }
        }
        output
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // FDK-AAC 2.0.3 CLDFB responses at independent positions, lags and
    // bands. Check both quadrature components and both synthesis widths.
    #[test]
    fn low_delay_filterbank_impulses_match_the_complex_reference() {
        // The reference also quantizes its rotations. Across all impulse
        // positions this differs from the floating modulation by at most
        // 6.49e-5 per unit input (analysis has gain two).
        const UNIT_ERROR: f64 = 6.5e-5;
        let bank = Bank::LowDelay;
        for (position, slot, band, real, imag) in [
            (0, 0, 0, 2_853_780, -2_997_388),
            (3, 1, 7, -2_551_828, 572_976),
            (23, 2, 17, -295_262, -893_814),
            (31, 4, 29, -26_842, -20_946),
        ] {
            let mut pcm = [0.; 320];
            pcm[position] = 1. / 32768.;
            let rows = Analysis::default().split(&pcm, 1, 0, 32, bank);
            let observed = rows[bank.history() + slot][band];
            // Analysis input 2^29, reference scales the transform by 1/128.
            let reference = C::new(f64::from(real), f64::from(imag)) / (1 << 21) as f64;
            assert!(
                (observed - reference).norm() < 2. * UNIT_ERROR,
                "{observed} {reference}"
            );
        }
        for (double, band, slot, position, reference) in [
            (false, 0, 0, 0, 6_762_496),
            (false, 7, 1, 5, -554_034_176),
            (false, 37, 2, 3, -92_720_128),
            (false, 31, 3, 31, -3_631_104),
            (true, 0, 0, 0, 4_337_664),
            (true, 7, 1, 5, 179_288_064),
            (true, 69, 2, 3, -235_196_416),
            (true, 63, 3, 63, -3_448_832),
        ] {
            let n = if double { 64 } else { 32 };
            let mut rows = [SILENCE; 10];
            let unit = 64. * 32768.;
            rows[0][band % n] = if band < n {
                C::new(unit, 0.)
            } else {
                C::new(0., unit)
            };
            let pcm = Synthesis::default().join(&rows, double, bank);
            let actual = pcm[slot * n + position];
            // Synthesis input 2^27 with fourfold output scaling.
            let expected = reference as f32 / (1 << 29) as f32;
            assert!(
                (actual - expected).abs() < UNIT_ERROR as f32,
                "{actual} {expected}"
            );
        }
    }
}
