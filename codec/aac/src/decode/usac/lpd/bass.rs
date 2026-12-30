//! USAC bass post-filter and core alignment, ISO/IEC 23003-3:2020 §7.17.
//! The post-filter always emits the preceding 64-sample subframe.
//! Disabling bass enhancement cannot discard its delay or pending tail.
use super::SAMPLES;
use crate::usac_frame::PitchLag;

const DELAY: usize = 12;
const MEMORY: usize = DELAY + SAMPLES;
const LOOK_BACK: usize = 96;
const ENERGY_FLOOR: f64 = 0.01;
// Symmetric response, measured with a unit residual on libxaac 2fbadd5.
const LOW_PASS: [f32; DELAY + 1] = [
    0.08825, 0.08641, 0.081074, 0.072768, 0.062294, 0.050623, 0.038774, 0.027692, 0.01813,
    0.010578, 0.005221, 0.001946, 0.000385,
];

#[derive(Clone)]
pub(super) struct BassFilter {
    signal: Vec<f32>,
    // Only activated lags require a correlation estimate. Delayed lags
    // remain attached to their original superframe's control bit.
    lags: Vec<Option<usize>>,
    noise: [f32; MEMORY],
}

impl BassFilter {
    pub(super) fn new(overlap: &[f32]) -> Self {
        let delay = overlap.len() - SAMPLES;
        let mut signal = vec![0.; PitchLag::MAX_WHOLE + delay];
        signal[PitchLag::MAX_WHOLE - SAMPLES..].copy_from_slice(overlap);
        Self {
            signal,
            lags: vec![None; delay / SAMPLES],
            noise: [0.; MEMORY],
        }
    }

    // §7.17. A voiced subframe extends over a transform boundary in
    // either direction, including when the boundary spans packets.
    pub(super) fn speech(&mut self, lag: Option<usize>, preceding: usize) {
        if lag.is_some() && preceding != 0 {
            let start = self.lags.len() - preceding;
            self.lags[start..].fill(lag);
        }
        self.lags.push(lag);
    }

    pub(super) fn transform(&mut self, samples: usize, follows_speech: bool) {
        let lag = self.lags.last().copied().flatten();
        let start = self.lags.len();
        self.lags.resize(start + samples / SAMPLES, None);
        if follows_speech {
            self.lags[start..start + 2].fill(lag);
        }
    }

    pub(super) fn render(&mut self, signal: &[f32], unresolved: usize) -> Vec<f32> {
        let frame = signal.len() - self.pending().len();
        debug_assert_eq!(signal.len(), (self.lags.len() + 1) * SAMPLES);
        // A TCX flank may just have replaced part of the pending signal.
        self.signal.truncate(PitchLag::MAX_WHOLE - SAMPLES);
        self.signal.extend_from_slice(signal);
        // Preserve the pending TCX flank for its successor, but a long
        // pitch must not borrow these unfinished samples as lookahead.
        let ready = self.signal.len() - unresolved;
        let pcm = filter(
            &self.signal[..ready],
            &mut self.noise,
            self.lags.drain(..frame / SAMPLES),
        );
        self.signal.drain(..frame);
        pcm
    }

    pub(super) fn pending(&self) -> &[f32] {
        &self.signal[PitchLag::MAX_WHOLE - SAMPLES..]
    }

    /// §7.17. The FD frame consumes the remaining half-frame of LPD.
    /// Reuse the last lag over the switch, then drain the low-pass memory.
    pub(super) fn finish(&self, block: &mut [f32], short: bool) {
        let tail = self.lags.last().copied().flatten();
        let continued = if short { 1 } else { 2 };
        let lags = self
            .lags
            .iter()
            .copied()
            .chain(std::iter::repeat_n(tail, continued))
            .chain([None; 2]);
        let mut signal = self.signal[..PitchLag::MAX_WHOLE - SAMPLES].to_vec();
        signal.extend_from_slice(block);
        let mut noise = self.noise;
        let filtered = filter(&signal, &mut noise, lags);
        block[..filtered.len()].copy_from_slice(&filtered);
    }
}

fn filter(
    signal: &[f32],
    memory: &mut [f32; MEMORY],
    lags: impl Iterator<Item = Option<usize>>,
) -> Vec<f32> {
    let mut pcm = Vec::with_capacity(lags.size_hint().0 * SAMPLES);
    for (i, lag) in lags.enumerate() {
        let at = PitchLag::MAX_WHOLE + i * SAMPLES;
        // Pure TCX has no pitch. After a switch, drain any prior
        // correction before bypassing the low-pass calculation.
        if lag.is_none() && *memory == [0.; MEMORY] {
            pcm.extend_from_slice(&signal[at - SAMPLES..at]);
            continue;
        }
        let residual = lag.map_or([0.; SAMPLES], |lag| difference(signal, at, lag));
        subtract_low_band(memory, &residual, &signal[at - SAMPLES..at], &mut pcm);
    }
    pcm
}

fn energy(x: &[f32]) -> f64 {
    ENERGY_FLOOR + x.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>()
}

fn correlation(x: &[f32], y: &[f32]) -> f64 {
    x.iter()
        .zip(y)
        .map(|(&a, &b)| f64::from(a) * f64::from(b))
        .sum()
}

fn difference(signal: &[f32], at: usize, lag: usize) -> [f32; SAMPLES] {
    let current = &signal[at..at + SAMPLES];
    let delayed = &signal[at - lag..at - lag + SAMPLES];
    let numerator = correlation(current, delayed);
    if numerator <= 0. {
        return [0.; SAMPLES];
    }
    let power = delayed.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>();
    let mut gain = (numerator / (power + 1e-6)).min(1.);

    // Test for a half-pitch period over the current and preceding 96 samples.
    let half = lag / 2;
    let x = &signal[at - LOOK_BACK..at + SAMPLES];
    let y = &signal[at - LOOK_BACK - half..at + SAMPLES - half];
    let similarity = (ENERGY_FLOOR + correlation(x, y)) / (energy(x) * energy(y)).sqrt();
    let period = if similarity > 0.95 { half } else { lag };

    // The last subframes may lack some or all of the forward reference.
    let available = signal.len().saturating_sub(at + period).min(SAMPLES);
    if available > 0 {
        let forward = &signal[at + period..at + period + available];
        gain = gain.min((energy(&current[..available]) / energy(forward)).sqrt());
    }
    std::array::from_fn(|i| {
        let past = signal[at + i - period];
        let predicted = if i < available {
            0.5 * (past + signal[at + i + period])
        } else {
            past
        };
        0.5 * gain as f32 * (current[i] - predicted)
    })
}

fn subtract_low_band(
    memory: &mut [f32; MEMORY],
    residual: &[f32; SAMPLES],
    delayed: &[f32],
    output: &mut Vec<f32>,
) {
    let mut buffer = [0.; MEMORY + SAMPLES];
    buffer[..MEMORY].copy_from_slice(memory);
    buffer[MEMORY..].copy_from_slice(residual);
    memory.copy_from_slice(&buffer[SAMPLES..]);
    for (i, &sample) in delayed.iter().enumerate() {
        let center = DELAY + i;
        let mut low = LOW_PASS[0] * buffer[center];
        for j in 1..=DELAY {
            low += LOW_PASS[j] * (buffer[center - j] + buffer[center + j]);
        }
        output.push(sample - low);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn half_pitch_changes_the_reference_but_keeps_the_original_gain() {
        // Gain = 1/4 at the signalled lag. Both 160-point windows are
        // constant, so the half-period reference has unit similarity.
        let mut signal = [0.; 448];
        signal[..64].fill(4.);
        signal[96..256].fill(2.);
        signal[288..].fill(1.);
        assert_eq!(difference(&signal, 384, 384), [-0.125; SAMPLES]);
    }

    #[test]
    fn the_last_short_frame_subframe_can_exhaust_the_forward_reference() {
        // A 768-point frame provides 384 samples from the last estimate.
        let at = PitchLag::MAX_WHOLE;
        for (lag, available) in [(360, 24), (411, 0)] {
            let mut signal = vec![0.; at + 384];
            signal[at - lag..at - lag + SAMPLES].fill(4.);
            signal[at..at + SAMPLES].fill(1.);
            let delta = difference(&signal, at, lag);
            assert!(delta[..available].iter().all(|&v| v == -0.125));
            assert!(delta[available..].iter().all(|&v| v == -0.375));
        }
    }
}
