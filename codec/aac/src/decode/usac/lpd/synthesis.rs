//! Prediction, de-emphasis and aliasing correction for FD and LPD. Samples stay
//! in signed 16-bit units until the core frame leaves the post-filter.
use super::{ORDER, SAMPLES};
use crate::{
    decode::filterbank,
    usac_frame::{AvqIndex, FacData, LpCoefficients},
};

const EMPHASIS: f64 = 0.68;

#[derive(Clone, Default)]
pub(super) struct Synthesis {
    // Most recent pre-emphasized sample first.
    past: [f64; ORDER],
    last: f64,
}

impl Synthesis {
    fn remember(&mut self, sample: f64) {
        self.past.copy_within(..ORDER - 1, 1);
        self.past[0] = sample;
    }

    fn prediction(&self, filter: &LpCoefficients) -> f64 {
        filter.coefficients()[1..]
            .iter()
            .zip(&self.past)
            .map(|(a, y)| a * y)
            .sum()
    }

    // §§7.14–7.15. Final samples seed both synthesis and the adaptive
    // codebook. Compute the residual from the *uncorrected* past of each
    // pre-emphasized sample, before inserting that sample.
    pub(super) fn residuals(
        &mut self,
        overlap: &[f32],
        filter: &LpCoefficients,
    ) -> impl ExactSizeIterator<Item = f32> {
        overlap.iter().map(|&v| {
            let current = f64::from(v) - EMPHASIS * self.last;
            let residual = current + self.prediction(filter);
            self.remember(current);
            self.last = f64::from(v);
            residual as f32
        })
    }

    fn sample(&mut self, filter: &LpCoefficients, excitation: f32) -> f32 {
        let sample = f64::from(excitation) - self.prediction(filter);
        self.remember(sample);
        self.last = sample + EMPHASIS * self.last;
        self.last as f32
    }

    pub(super) fn render(
        &mut self,
        filter: &LpCoefficients,
        excitation: &[f32; SAMPLES],
        output: &mut Vec<f32>,
    ) {
        output.extend(excitation.iter().map(|&x| self.sample(filter, x)));
    }

    // §7.16.3. Fold the end of the previous speech signal and the
    // zero-input response into the rising half of the transition.
    pub(super) fn fade_out(&self, filter: &LpCoefficients, past: &[f32], next: &mut [f32]) {
        let mut prediction = self.clone();
        let length = next.len();
        for (i, (x, &delayed)) in next.iter_mut().zip(past.iter().rev()).enumerate() {
            let rising = filterbank::sine_slope(2 * length, length + i);
            let falling = filterbank::sine_slope(2 * length, length - 1 - i);
            *x +=
                prediction.sample(filter, 0.) * (1. - rising * rising) + delayed * rising * falling;
        }
    }
}

/// §7.16.3. The left slope for a speech predecessor is a sine of
/// length 2L. The second short transform starts just after this ramp.
pub(in super::super) fn window(imdct: &[f32], block: &mut [f32], short: bool) {
    let n = block.len();
    let length = FacData::length(n, short);
    let (past, next) = block.split_at_mut(n / 2);
    past.fill(0.);
    if short {
        next[..length].copy_from_slice(&imdct[length..2 * length]);
    } else {
        next.copy_from_slice(&imdct[n / 2..n]);
    }
    for (i, v) in next[..length].iter_mut().enumerate() {
        *v *= filterbank::sine_slope(2 * length, length + i);
    }
}

/// §7.16.3. For a transition, use the outgoing transform before
/// applying its ordinary right ramp. The first half of the falling
/// sine flank ends at the ACELP boundary, regardless of window shape
/// and even if the bitstream carries no correction data.
pub(super) fn fd_overlap(half: &[f32], length: usize) -> Vec<f32> {
    let mut result: Vec<_> = half
        .iter()
        .map(|&v| v * filterbank::PCM_SCALE as f32)
        .collect();
    let start = half.len() - length;
    for (i, v) in result[start..].iter_mut().enumerate() {
        *v *= filterbank::sine_slope(2 * length, 2 * length - 1 - i);
    }
    result
}

pub(super) fn gain(index: u8) -> f64 {
    const GAIN_DIVISOR: f64 = 28.;
    10.0_f64.powf(f64::from(index) / GAIN_DIVISOR)
}

pub(super) fn weighted(filter: &LpCoefficients) -> [f64; ORDER] {
    const WEIGHT: f64 = 0.92;
    std::array::from_fn(|i| filter.coefficients()[i + 1] * WEIGHT.powi((i + 1) as i32))
}

/// §7.16.3. Both directions use zero initial memory. When going back
/// to FD the filter continues for a second FAC length with no excitation.
pub(super) fn add_fac(output: &mut [f32], fac: &FacData, filter: &LpCoefficients) {
    let spectrum = fac_lines(&fac.code_book_indices);
    correct(output, &spectrum, gain(fac.fac_gain), filter);
}

pub(super) fn fac_lines(indices: &[AvqIndex]) -> Vec<f32> {
    indices
        .iter()
        .flat_map(|index| index.coefficients())
        .map(|v| v as f32)
        .collect()
}

/// Both FAC forms use a zero-state weighted LP synthesis. The FD
/// correction signals its own gain. LPD uses the adjacent TCX energy.
pub(super) fn correct<'a>(
    output: impl IntoIterator<Item = &'a mut f32>,
    spectrum: &[f32],
    gain: f64,
    filter: &LpCoefficients,
) {
    let residual = filterbank::dct_iv(spectrum, 1.);
    let taps = weighted(filter);
    let output = output.into_iter();
    let (len, _) = output.size_hint();
    debug_assert!(len == residual.len() || len == 2 * residual.len());
    let mut past = [0.; ORDER];
    for (dest, value) in output.zip(residual.into_iter().chain(std::iter::repeat(0.))) {
        let predicted: f64 = taps.iter().zip(&past).map(|(a, y)| a * y).sum();
        let sample = gain * f64::from(value) - predicted;
        past.copy_within(..ORDER - 1, 1);
        past[0] = sample;
        *dest += sample as f32;
    }
}
