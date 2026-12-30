//! §§4.6.18.4, 4.6.19. Complex analysis and synthesis quadrature mirror banks.
//! The modulation matrices factor into a positive-sign FFT and two
//! rotations. The LC inverse transform uses the same FFT.

use std::{f64::consts::PI, sync::OnceLock};

use num::complex::Complex64 as C;

use super::filterbank::Fourier;
use prototype::prototype;

pub(super) const BANDS: usize = 64;
pub(super) type Row = [C; BANDS];
pub(super) const SILENCE: Row = [C::new(0., 0.); BANDS];

mod cldfb;
pub(super) mod critical;
pub(super) mod hybrid;
mod mps;
mod prototype;

/// SBR keeps two predictor rows and up to three envelope time slots of
/// overlap. ELD has no such overlap and uses different filters.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Bank {
    Standard,
    /// USAC with a 768-sample core and the full SBR synthesis bank.
    Usac8To3,
    /// USAC with a 1024-sample core and four QMF rows per time slot.
    Usac4To1,
    LowDelay,
    Spatial,
}

impl Bank {
    pub(super) const fn analysis_bands(self) -> usize {
        match self {
            Self::Usac4To1 => 16,
            Self::Usac8To3 => 24,
            Self::Standard | Self::LowDelay | Self::Spatial => 32,
        }
    }

    pub(super) const fn slots(self, samples: usize) -> usize {
        samples / self.analysis_bands()
    }

    // ISO/IEC 23003-3:2020 §7.5.5.2. RATE scales the envelope
    // boundaries and the three-slot overlap, but not the predictor order.
    pub(super) const fn envelope_rate(self) -> usize {
        match self {
            Self::Usac4To1 => 4,
            Self::Standard | Self::Usac8To3 => 2,
            Self::LowDelay | Self::Spatial => 1,
        }
    }

    pub(super) const fn history(self) -> usize {
        let overlap = match self {
            Self::Standard | Self::Usac8To3 | Self::Usac4To1 => 3 * self.envelope_rate(),
            Self::LowDelay | Self::Spatial => 0,
        };
        2 + overlap
    }
}

fn prototype_window(n: usize) -> Vec<f64> {
    (0..n * 10)
        .map(|i| {
            let (index, rem) = (i * 64 / n, i * 64 % n);
            let a = prototype(index);
            if rem == 0 {
                a
            } else {
                a + (prototype(index + 1) - a) * (rem as f64 / n as f64)
            }
        })
        .collect()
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
            // ISO/IEC 23003-3:2020 Figures 5 and 14. Sample the
            // prototype every 64/N taps and shift by N/64 samples.
            // Only the 24-band analysis bank needs interpolation.
            Bank::Standard | Bank::Usac8To3 | Bank::Usac4To1 => (
                -(n as f64 / 64.) * unit,
                -255. * PI / 128.,
                prototype_window(n),
            ),
            // Low-delay MPEG Surround works directly on these subbands,
            // including when the low bands are supplied by LD-SBR.
            Bank::Spatial => ((1. - 2. * n as f64) * unit, unit, mps::window(n)),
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
        Self::modulated(
            n,
            window,
            |bin| C::from_polar(64. / n as f64, analysis_phase * bin),
            |bin| C::from_polar(1. / 64., synthesis_phase * bin),
        )
    }

    fn modulated(
        n: usize,
        window: Vec<f64>,
        analysis: impl Fn(f64) -> C,
        synthesis: impl Fn(f64) -> C,
    ) -> Self {
        let size = 2 * n;
        let unit = PI / size as f64;
        Self {
            window,
            fft: Fourier::new(size),
            rotate: (0..size)
                .map(|i| C::from_polar(1., i as f64 * unit))
                .collect(),
            analysis: (0..n).map(|k| analysis(k as f64 + 0.5)).collect(),
            synthesis: (0..n).map(|k| synthesis(k as f64 + 0.5)).collect(),
        }
    }

    fn analysis(bank: Bank) -> &'static Self {
        static USAC_16: OnceLock<Plan> = OnceLock::new();
        static USAC_24: OnceLock<Plan> = OnceLock::new();
        match bank {
            Bank::Usac4To1 => USAC_16.get_or_init(|| Self::new(2 * bank.analysis_bands(), bank)),
            Bank::Usac8To3 => USAC_24.get_or_init(|| Self::new(2 * bank.analysis_bands(), bank)),
            Bank::Standard | Bank::LowDelay | Bank::Spatial => Self::bank(false, bank),
        }
    }

    fn bank(full_width: bool, bank: Bank) -> &'static Self {
        static SMALL: OnceLock<Plan> = OnceLock::new();
        static LARGE: OnceLock<Plan> = OnceLock::new();
        static LD_SMALL: OnceLock<Plan> = OnceLock::new();
        static LD_LARGE: OnceLock<Plan> = OnceLock::new();
        static MPS_SMALL: OnceLock<Plan> = OnceLock::new();
        static MPS_LARGE: OnceLock<Plan> = OnceLock::new();
        let plan = match (bank, full_width) {
            (Bank::Spatial, false) => &MPS_SMALL,
            (Bank::Spatial, true) => &MPS_LARGE,
            (Bank::Standard | Bank::Usac8To3 | Bank::Usac4To1, false) => &SMALL,
            (Bank::Standard | Bank::Usac8To3 | Bank::Usac4To1, true) => &LARGE,
            (Bank::LowDelay, false) => &LD_SMALL,
            (Bank::LowDelay, true) => &LD_LARGE,
        };
        plan.get_or_init(|| Self::new(if full_width { 128 } else { 64 }, bank))
    }
}

/// Reused for every slot in one analysis or synthesis pass.
struct Work {
    input: [C; 2 * BANDS],
    bins: [C; 2 * BANDS],
}

impl Work {
    fn new() -> Self {
        Self {
            input: [C::default(); 2 * BANDS],
            bins: [C::default(); 2 * BANDS],
        }
    }
}

impl Plan {
    fn analyze(&self, x: &[f64], low: &mut [C], work: &mut Work) {
        let Work { input, bins } = work;
        let n = self.analysis.len();
        let size = 2 * n;
        for (i, sample) in input[..size].iter_mut().enumerate() {
            let mut sum = 0.;
            for j in (i..10 * n).step_by(size) {
                sum += x[j] * self.window[j];
            }
            *sample = self.rotate[i] * sum;
        }
        self.fft.run(&input[..size], &mut bins[..size]);
        for k in 0..n {
            low[k] = bins[k] * self.analysis[k];
        }
    }
    fn synthesize(&self, v: &mut [f64], row: &[C], work: &mut Work, mut write: impl FnMut(f64)) {
        let Work { input, bins } = work;
        let n = self.synthesis.len();
        let size = 2 * n;
        v.copy_within(..9 * size, size);
        input[n..size].fill(C::default());
        for k in 0..n {
            input[k] = row[k] * self.synthesis[k];
        }
        self.fft.run(&input[..size], &mut bins[..size]);
        for i in 0..size {
            v[i] = (bins[i] * self.rotate[i]).re;
        }
        for k in 0..n {
            let mut sum = 0.;
            for part in 0..10 {
                let pos = part * size + (part & 1) * n + k;
                sum += v[pos] * self.window[part * n + k];
            }
            write(sum);
        }
    }
}

#[derive(Default, Clone)]
pub(super) struct Analysis {
    samples: Vec<f64>,
    delayed: Vec<Row>,
}

impl Analysis {
    /// The predictor and overlap rows precede this block. A new header
    /// can raise the crossover while those rows are still in use. Keep
    /// every analysis band until the current packet chooses its patches.
    pub fn split(&mut self, pcm: &[f32], channels: usize, channel: usize, bank: Bank) -> Vec<Row> {
        let history = bank.history();
        let mut rows = Vec::with_capacity(history + bank.slots(pcm.len() / channels));
        self.delayed.resize(history, SILENCE);
        rows.extend_from_slice(&self.delayed);
        self.transform(pcm, channels, channel, Plan::analysis(bank), &mut rows);
        self.delayed.copy_from_slice(&rows[rows.len() - history..]);
        rows
    }

    /// Without SBR the mono ELD core directly drives a full-width bank.
    pub(super) fn downmix(&mut self, pcm: &[f32], bands: usize) -> Vec<Row> {
        let mut rows = Vec::with_capacity(pcm.len() / bands);
        self.transform(pcm, 1, 0, Plan::bank(bands == 64, Bank::Spatial), &mut rows);
        rows
    }

    fn transform(
        &mut self,
        pcm: &[f32],
        channels: usize,
        channel: usize,
        plan: &Plan,
        rows: &mut Vec<Row>,
    ) {
        let n = plan.analysis.len();
        let x = &mut self.samples;
        x.resize(plan.window.len(), 0.);
        let mut work = Work::new();
        for next in pcm.chunks_exact(n * channels) {
            x.copy_within(..9 * n, n);
            for i in 0..n {
                x[n - 1 - i] = 32768. * f64::from(next[i * channels + channel]);
            }
            let mut low = SILENCE;
            plan.analyze(x, &mut low, &mut work);
            rows.push(low);
        }
    }
}

#[derive(Default, Clone)]
pub(super) struct Synthesis {
    history: Vec<f64>,
}

impl Synthesis {
    pub fn join(&mut self, rows: &[Row], full_width: bool, bank: Bank) -> Vec<f32> {
        let n = if full_width { 64 } else { 32 };
        let size = 2 * n;
        let plan = Plan::bank(full_width, bank);
        let mut output = Vec::with_capacity(n * rows.len());
        let v = &mut self.history;
        v.resize(size * 10, 0.);
        let mut work = Work::new();
        for row in rows {
            plan.synthesize(v, row, &mut work, |sum| output.push((sum / 32768.) as f32));
        }
        output
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Walk every window tap of a stereo impulse and compare all complex
    // bins against the direct modulation matrix from the standard.
    fn check_analysis_impulses(
        bank: Bank,
        bands: usize,
        shift: f64,
        scale: f64,
        window: impl Fn(usize) -> f64,
    ) {
        for position in 0..bands {
            let mut core = vec![0.; 2 * 10 * bands];
            core[2 * position + 1] = 1. / 32768.;
            let rows = Analysis::default().split(&core, 2, 1, bank);
            assert_eq!(rows.len(), bank.history() + 10);
            for (slot, row) in rows[bank.history()..].iter().enumerate() {
                let tap = slot * bands + (bands - 1 - position);
                let n = (tap % (2 * bands)) as f64;
                for (k, &bin) in row[..bands].iter().enumerate() {
                    let angle = PI * (k as f64 + 0.5) * (2. * n - shift) / (2 * bands) as f64;
                    let direct = C::from_polar(scale, angle) * window(tap);
                    assert!((bin - direct).norm() < 1e-12, "{tap} {k}");
                }
                assert_eq!(row[bands..], SILENCE[bands..]);
            }
        }
    }

    #[test]
    fn usac_24_band_impulses_follow_the_fractional_window_and_phase() {
        // Figure 5.
        check_analysis_impulses(Bank::Usac8To3, 24, 0.375, 8. / 3., |tap| {
            let i = tap * 8 / 3;
            let rem = (tap * 8 % 3) as f64;
            ((3. - rem) * prototype(i) + rem * prototype(i + 1)) / 3.
        });
    }

    #[test]
    fn quad_rate_impulses_use_every_fourth_tap_and_a_quarter_sample_shift() {
        // Figure 14.
        assert_eq!(Bank::Usac4To1.history(), 14);
        check_analysis_impulses(Bank::Usac4To1, 16, 0.25, 4., |tap| prototype(4 * tap));
    }

    #[test]
    fn overlap_keeps_analysis_bands_above_the_previous_crossover() {
        let mut analysis = Analysis::default();
        let mut core = [0.; 1024];
        core[25 * 32 + 3] = 0.25;
        let first = analysis.split(&core, 1, 0, Bank::Standard);
        let next = analysis.split(&[0.; 1024], 1, 0, Bank::Standard);
        let overlap = Bank::Standard.history();
        assert_eq!(&next[..overlap], &first[first.len() - overlap..]);
        // Raising kx from 13 to 15 exposes two more core bands in the
        // six synthesis slots following the two predictor rows.
        for band in 13..15 {
            assert!(next[2..overlap].iter().any(|row| row[band].norm_sqr() > 1.));
        }
    }

    #[test]
    fn spatial_banks_preserve_phase_and_delay_at_both_widths() {
        // FDK-AAC 2.0.3 MPSLDFB. Excite independent real and imaginary
        // synthesis inputs. Check each component, including the final tap.
        for (width, position, slot, band, re, im, syn_re, syn_im) in [
            (32, 0, 0, 0, 6910, -170, 556032, -14336),
            (32, 3, 3, 7, -362126, 571866, 236140544, -372895744),
            (32, 15, 6, 13, -4634, -37604, -610304, -4943872),
            (32, 31, 9, 29, 378, 3050, 7168, 64512),
            (64, 0, 0, 0, 1024, -13, 423936, -6144),
            (64, 3, 3, 7, -239472, -69446, 439865344, 127563776),
            (64, 15, 6, 13, -10426, 11796, -3670016, 4147200),
            (64, 31, 9, 29, -764, 46, 194560, -12288),
        ] {
            let mut pcm = vec![0.; width * 10];
            pcm[position] = 1. / 32768.;
            let actual = Analysis::default().downmix(&pcm, width)[slot][band];
            let expected = C::new(f64::from(re), f64::from(im)) / (1 << 21) as f64;
            assert!(
                (actual - expected).norm() < 1.3e-4,
                "{width} {slot}: {actual:?} {expected:?}"
            );
            let unit = 64. * 32768.;
            for (input, value) in [(C::new(unit, 0.), syn_re), (C::new(0., unit), syn_im)] {
                let mut rows = [SILENCE; 10];
                rows[0][band] = input;
                let samples = Synthesis::default().join(&rows, width == 64, Bank::Spatial);
                let actual = samples[slot * width + position];
                let expected = value as f32 / (1 << 29) as f32;
                assert!(
                    (actual - expected).abs() < 6.5e-5,
                    "{width} {slot}: {actual} {expected}"
                );
            }
        }
        for width in [32, 64] {
            let mut pcm = vec![0.; width * 16];
            pcm[7] = 1.;
            let rows = Analysis::default().downmix(&pcm, width);
            let output = Synthesis::default().join(&rows, width == 64, Bank::Spatial);
            let (peak, amplitude) = output
                .iter()
                .enumerate()
                .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
                .unwrap();
            assert_eq!(peak, 7 + 4 * width);
            assert!((*amplitude - 1.).abs() < 0.001, "{amplitude}");
        }
    }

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
            let rows = Analysis::default().split(&pcm, 1, 0, bank);
            let observed = rows[bank.history() + slot][band];
            // Analysis input 2^29, reference scales the transform by 1/128.
            let reference = C::new(f64::from(real), f64::from(imag)) / (1 << 21) as f64;
            assert!(
                (observed - reference).norm() < 2. * UNIT_ERROR,
                "{observed} {reference}"
            );
        }
        for (full_width, band, slot, position, reference) in [
            (false, 0, 0, 0, 6_762_496),
            (false, 7, 1, 5, -554_034_176),
            (false, 37, 2, 3, -92_720_128),
            (false, 31, 3, 31, -3_631_104),
            (true, 0, 0, 0, 4_337_664),
            (true, 7, 1, 5, 179_288_064),
            (true, 69, 2, 3, -235_196_416),
            (true, 63, 3, 63, -3_448_832),
        ] {
            let n = if full_width { 64 } else { 32 };
            let mut rows = [SILENCE; 10];
            let unit = 64. * 32768.;
            rows[0][band % n] = if band < n {
                C::new(unit, 0.)
            } else {
                C::new(0., unit)
            };
            let pcm = Synthesis::default().join(&rows, full_width, bank);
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
