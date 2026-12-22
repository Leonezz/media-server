//! Pitch and short-term synthesis, followed by the stereo predictor.
//! At each gain change the LPC memories are expressed in the new
//! quantizer's units. Only the output used for rewhitening is clipped.

use super::{excitation::MAX_SAMPLES, parameters::Frame, predictor::MAX_ORDER, reciprocal};

// Maximum 18 ms lag at WB, two earlier samples for the five LTP taps,
// and one LP filter's worth of history to rewhiten the oldest input.
const HISTORY: usize = 18 * 16 + 2 + MAX_ORDER;

#[derive(Clone)]
pub(super) struct Synthesis {
    history: [i16; HISTORY],
    prior_lpc: [i32; MAX_ORDER],
    prior_gain: i32,
}

impl Default for Synthesis {
    fn default() -> Self {
        Self {
            history: [0; HISTORY],
            prior_lpc: [0; MAX_ORDER],
            prior_gain: 0,
        }
    }
}

fn clamp32(value: i64) -> i32 {
    value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

fn rescale(samples: &mut [i32], ratio: i64) {
    for x in samples {
        *x = clamp32((i64::from(*x) * ratio) >> 16);
    }
}

// Rescale the prediction memory once per subframe. Refining the
// quotient itself preserves the rounding of each preceding gain change.
fn gain_ratio_q16(a: i32, b: i32) -> i64 {
    if a == 0 {
        return 0;
    }
    let ai = 32 - a.leading_zeros();
    let bi = 32 - b.leading_zeros();
    let x = i64::from(a) << (31 - ai);
    let y = i64::from(b) << (31 - bi);
    let approx = ((1i64 << 29) - 1) / (y >> 16);
    let q = (x * approx) >> 16;
    let resid = x - (((y * q) >> 32) << 3);
    let refined = q + ((resid * approx) >> 16);
    if ai > bi + 13 {
        refined << (ai - bi - 13)
    } else {
        refined >> (13 + bi - ai)
    }
}

impl Synthesis {
    pub(super) fn render(&mut self, frame: &Frame, output: &mut [i16]) {
        let mut pcm = [0i16; HISTORY + MAX_SAMPLES];
        let mut lpc = [0i32; MAX_ORDER + MAX_SAMPLES];
        let mut residual = [0i32; HISTORY + MAX_SAMPLES];
        pcm[..HISTORY].copy_from_slice(&self.history);
        lpc[..MAX_ORDER].copy_from_slice(&self.prior_lpc);
        let n = frame.layout.subframe_samples();
        for s in 0..frame.layout.subframes {
            let j = s * n;
            let coeff = frame.predictor.taps(s, frame.layout.order());
            let gain = frame.gains[s].linear;
            let ratio = gain_ratio_q16(self.prior_gain, gain);
            if gain != self.prior_gain {
                rescale(&mut lpc[j..j + MAX_ORDER], ratio);
            }
            if let Some(pitch) = &frame.pitch {
                let lag = usize::from(pitch.lags[s]);
                let first = HISTORY + j;
                let start = first - lag - 2;
                if s == 0 || (s == 2 && frame.predictor.interpolation < 4) {
                    // The LPC filter changed. Recover a normalized Q15
                    // residual from previously emitted, clipped samples.
                    let (inverse, bits) = reciprocal(i64::from(gain));
                    let mut inv = inverse >> (bits - 17);
                    if s == 0 {
                        inv = ((inv * i64::from(pitch.scale)) >> 16) << 2;
                    }
                    for i in start..first {
                        let mut error = i64::from(pcm[i]) << 12;
                        for (k, &a) in coeff.iter().enumerate() {
                            error -= i64::from(pcm[i - k - 1]) * i64::from(a);
                        }
                        let whitened = ((error + 2048) >> 12).clamp(-32768, 32767);
                        residual[i] = ((inv * whitened) >> 16) as i32;
                    }
                } else if gain != self.prior_gain {
                    rescale(&mut residual[start..first], ratio);
                }
            }
            self.prior_gain = gain;
            for t in j..j + n {
                // Q23 normalized excitation becomes Q14 in signed PCM
                // sample units. Each predictor adds half its tap count
                // to compensate for the per-product truncation.
                let mut sample = i64::from(frame.excitation.samples[t]) << 6;
                if let Some(pitch) = &frame.pitch {
                    let delayed = HISTORY + t - usize::from(pitch.lags[s]) + 2;
                    let mut prediction = 2;
                    for (k, &b) in pitch.filters[s].iter().enumerate() {
                        prediction += (i64::from(residual[delayed - k]) * i64::from(b)) >> 9;
                    }
                    sample += prediction << 1;
                }
                residual[HISTORY + t] = clamp32(sample << 1);
                let mut prediction = coeff.len() as i64 / 2;
                for (k, &a) in coeff.iter().enumerate() {
                    prediction += (i64::from(lpc[MAX_ORDER + t - k - 1]) * i64::from(a)) >> 16;
                }
                let scaled = clamp32(sample + (prediction << 4));
                lpc[MAX_ORDER + t] = scaled;
                let amplitude = (i64::from(scaled) * i64::from(gain) + (1 << 29)) >> 30;
                pcm[HISTORY + t] = amplitude.clamp(-32768, 32767) as i16;
                output[t] = pcm[HISTORY + t];
            }
        }
        self.history
            .copy_from_slice(&pcm[output.len()..HISTORY + output.len()]);
        self.prior_lpc
            .copy_from_slice(&lpc[output.len()..MAX_ORDER + output.len()]);
    }
}

#[derive(Clone, Default)]
pub(super) struct Stereo {
    mid: [i32; 2],
    side: i32,
    prior: [i16; 2],
}

impl Stereo {
    /// The interpolation lasts eight milliseconds at the LP sample rate.
    /// Mono shares the one-sample delay so it can switch to stereo in place.
    pub(super) fn unmix(
        &mut self,
        mid: &mut [i16],
        side: &mut [i16],
        weights: Option<[i16; 2]>,
        khz: usize,
    ) {
        let length = 8 * khz;
        let target = weights.unwrap_or_default().map(i32::from);
        let mut current = self.prior.map(i32::from);
        let delta: [i32; 2] = std::array::from_fn(|k| {
            ((target[k] - current[k]) * (65536 / length as i32) + 32768) >> 16
        });
        for (i, (m, s)) in mid.iter_mut().zip(side).enumerate() {
            let [older, previous] = self.mid;
            let next = i32::from(*m);
            self.mid = [previous, next];
            if weights.is_some() {
                if i < length {
                    current[0] += delta[0];
                    current[1] += delta[1];
                } else {
                    current = target;
                }
                let low = older + 2 * previous + next;
                let band = (i64::from(low) * i64::from(current[0])) >> 7;
                let flat = (i64::from(previous) * i64::from(current[1])) >> 5;
                let diff = self.side + ((band + flat + 128) >> 8) as i32;
                self.side = i32::from(*s);
                *m = (previous + diff).clamp(-32768, 32767) as i16;
                *s = (previous - diff).clamp(-32768, 32767) as i16;
            } else {
                self.side = 0;
                *m = previous as i16;
            }
        }
        self.prior = weights.unwrap_or_default();
    }
}
