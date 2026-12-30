//! ISO/IEC 23003-3:2020 §§7.14.5–7.14.6. Only the unenhanced
//! excitation feeds back into the adaptive codebook.
use super::SAMPLES;
use crate::usac_frame::{AcelpInnovation, AcelpSubframe, PitchLag};

const PHASES: usize = PitchLag::RESOLUTION as usize;
const SIDE: usize = 16;
const PAST: usize = PitchLag::MAX_WHOLE + SIDE;

// Impulse response at quarter-sample spacing, measured with libxaac
// 2fbadd5 and checked against FDK AAC 2.0.3 to half a Q15 step.
const INTERPOLATION: [f32; PHASES * SIDE + 1] = [
    0.94, 0.85639, 0.632268, 0.33756, 0.059072, -0.131059, -0.199393, -0.158569, -0.056359,
    0.047606, 0.106749, 0.103705, 0.052062, -0.015182, -0.063705, -0.07366, -0.046497, -0.000983,
    0.038227, 0.053143, 0.040059, 0.009308, -0.021674, -0.037767, -0.033186, -0.013028, 0.010702,
    0.025901, 0.026318, 0.013821, -0.003645, -0.016813, -0.019855, -0.012766, -0.00053, 0.01008,
    0.014122, 0.010657, 0.002594, -0.005363, -0.009344, -0.008101, -0.003182, 0.00233, 0.005635,
    0.005562, 0.002844, -0.000627, -0.002993, -0.003362, -0.002044, -0.000116, 0.001315, 0.001692,
    0.001151, 0.000259, -0.000417, -0.000618, -0.000434, -0.000133, 6.3e-05, 9.8e-05, 4.8e-05,
    7e-06, 0.0,
];

#[derive(Clone)]
pub(super) struct Excitation {
    // PAST committed samples, one subframe and a single lookahead sample.
    samples: [f32; PAST + SAMPLES + 1],
    threshold: f32,
}

pub(super) struct Contribution {
    pub raw: [f32; SAMPLES],
    pub enhanced: [f32; SAMPLES],
}

impl Excitation {
    pub(super) fn new() -> Self {
        Self {
            samples: [0.; PAST + SAMPLES + 1],
            threshold: 0.,
        }
    }

    /// A transform contributes the residual of its final, overlapped
    /// samples. The adaptive codebook and gain threshold span divisions.
    pub(super) fn remember(&mut self, residual: impl ExactSizeIterator<Item = f32>) {
        let keep = PAST.min(residual.len());
        let skip = residual.len() - keep;
        self.samples.copy_within(keep..PAST, 0);
        // Even a discarded prefix advances the pre-emphasis and LP memory.
        for (i, sample) in residual.enumerate() {
            if i >= skip {
                self.samples[PAST - keep + (i - skip)] = sample;
            }
        }
    }

    fn adaptive(&mut self, lag: PitchLag, full_band: bool) -> [f32; SAMPLES] {
        let delay = usize::from(lag.whole_samples());
        let phase = usize::from(lag.fraction());
        // For short lags interpolation reads its own earlier results.
        // Even at the minimum delay (16) the newest input is i - 1.
        for i in PAST..=PAST + SAMPLES {
            let t = i - delay;
            let mut sample = 0.;
            for k in 0..SIDE {
                let tap = k * PHASES;
                sample += self.samples[t + k] * INTERPOLATION[tap + phase]
                    + self.samples[t - k - 1] * INTERPOLATION[tap + PHASES - phase];
            }
            self.samples[i] = sample;
        }
        if full_band {
            return std::array::from_fn(|i| self.samples[PAST + i]);
        }
        // Smooth only after all 65 unfiltered predictions are ready.
        std::array::from_fn(|i| {
            let at = PAST + i;
            0.18 * (self.samples[at - 1] + self.samples[at + 1]) + 0.64 * self.samples[at]
        })
    }

    pub(super) fn generate(
        &mut self,
        subframe: &AcelpSubframe,
        lag: PitchLag,
        innovation: &AcelpInnovation,
        stability: f32,
    ) -> Contribution {
        let pitch_gain = subframe.gains.pitch_gain();
        let pitch = self
            .adaptive(lag, subframe.ltp_filtering_flag)
            .map(|v| v * pitch_gain);
        let gain = innovation.gain();
        let raw = std::array::from_fn(|i| pitch[i] + gain * innovation.samples()[i]);
        self.remember(raw.into_iter());

        let voicing = voicing(&pitch, innovation.energy, gain);
        let smoothing = 0.5 * (1. - voicing) * stability;
        let enhanced_gain = self.smooth_gain(gain, smoothing);
        let enhanced = enhance(pitch, innovation.samples(), enhanced_gain, voicing);
        Contribution { raw, enhanced }
    }

    fn smooth_gain(&mut self, gain: f32, smoothing: f32) -> f32 {
        const STEP: f32 = 1.19;
        self.threshold = self.threshold.clamp(gain / STEP, gain * STEP);
        gain + smoothing * (self.threshold - gain)
    }
}

// A finite, strongly amplified pitch vector can have energy above f32::MAX.
fn voicing(pitch: &[f32; SAMPLES], innovation_energy: f32, gain: f32) -> f32 {
    let periodic = pitch.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>();
    // The innovation energy includes the nonzero regularization term.
    let fixed = f64::from(innovation_energy) * f64::from(gain).powi(2);
    ((periodic - fixed) / (periodic + fixed)) as f32
}

fn enhance(
    mut pitch: [f32; SAMPLES],
    code: &[f32; SAMPLES],
    gain: f32,
    voicing: f32,
) -> [f32; SAMPLES] {
    const STRENGTH: f32 = 0.125;
    let emphasis = STRENGTH * (1. + voicing);
    for (i, out) in pitch.iter_mut().enumerate() {
        // The fixed-codebook contribution is zero outside this subframe.
        let prior = if i == 0 { 0. } else { code[i - 1] };
        let next = code.get(i + 1).copied().unwrap_or(0.);
        *out += gain * (code[i] - emphasis * (prior + next));
    }
    pitch
}

#[test]
fn voicing_retains_finite_ratios_above_single_precision_energy() {
    let pitch = [f32::MAX; SAMPLES];
    assert!(voicing(&pitch, SAMPLES as f32, f32::MAX).abs() < f32::EPSILON);
    assert_eq!(voicing(&pitch, 1., 1.), 1.);
}
