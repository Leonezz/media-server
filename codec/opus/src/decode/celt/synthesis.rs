//! Low-overlap inverse MDCT, pitch reinforcement and de-emphasis.
//! The transform uses a positive-sign mixed-radix DFT of N/2 complex
//! values. All four frame sizes are divisors of 960.

use std::{
    f64::consts::{FRAC_PI_2, TAU},
    sync::LazyLock,
};

use super::{CeltPostFilter, Geometry};

decoder_table! {
    TapSet, "opus.celt.tapset", "4.3.7.1", TAPS: [[f32; 3]; 3],
    [
        (0, [1256.0, 889.0, 531.0], "Symmetric post-filter coefficients g0, g1 and g2 in Q12."),
        (1, [1900.0, 1098.0, 0.0], "Symmetric post-filter coefficients g0, g1 and g2 in Q12."),
        (2, [3276.0, 410.0, 0.0], "Symmetric post-filter coefficients g0, g1 and g2 in Q12."),
    ]
}

#[derive(Clone, Copy, Default)]
struct Complex(f32, f32);

impl Complex {
    fn rotate(self, phase: usize) -> Self {
        let Self(c, s) = PHASES[phase];
        Self(c * self.0 - s * self.1, s * self.0 + c * self.1)
    }
}

const CIRCLE: usize = 8 * 960;
static PHASES: LazyLock<[Complex; CIRCLE]> = LazyLock::new(|| {
    std::array::from_fn(|i| {
        let (s, c) = (TAU * i as f64 / CIRCLE as f64).sin_cos();
        Complex(c as f32, s as f32)
    })
});

fn transform(input: &[Complex], stride: usize, out: &mut [Complex]) {
    let n = out.len();
    if n == 1 {
        out[0] = input[0];
        return;
    }
    let radix = if n.is_multiple_of(2) {
        2
    } else if n.is_multiple_of(3) {
        3
    } else {
        5
    };
    let width = n / radix;
    for (i, group) in out.chunks_exact_mut(width).enumerate() {
        transform(&input[i * stride..], stride * radix, group);
    }
    let scale = CIRCLE / n;
    for start in 0..width {
        let mut group = [Complex::default(); 5];
        for (slot, &value) in group.iter_mut().zip(out[start..].iter().step_by(width)) {
            *slot = value;
        }
        for bin in (start..n).step_by(width) {
            let mut acc = group[0];
            for (column, &value) in group[1..radix].iter().enumerate() {
                let term = value.rotate((column + 1) * bin % n * scale);
                acc.0 += term.0;
                acc.1 += term.1;
            }
            out[bin] = acc;
        }
    }
}

// Pair even bins with mirrored odd bins. The real and imaginary outputs
// of the rotated DFT give even and mirrored odd DCT-IV samples.
fn dct_iv(bins: &[f32], step: usize, out: &mut [f32]) {
    let n = out.len();
    let phase = 960 / n;
    let mut input = [Complex::default(); 480];
    let mut output = [Complex::default(); 480];
    for (i, x) in input[..n / 2].iter_mut().enumerate() {
        let pair = Complex(bins[2 * i * step], -bins[(n - 1 - 2 * i) * step]);
        *x = pair.rotate(4 * i * phase);
    }
    transform(&input[..n / 2], 1, &mut output[..n / 2]);
    for (i, x) in output[..n / 2].iter().enumerate() {
        let Complex(even, odd) = x.rotate((4 * i + 1) * phase);
        out[2 * i] = even;
        out[n - 1 - 2 * i] = odd;
    }
}

const LAP: usize = 120;
// RFC 6716 §4.3.7, Vorbis window. Erratum 8881 clarifies the placement
// of the square on the inner sine. W(i)^2 + W(119-i)^2 = 1.
static WINDOW: LazyLock<[f32; LAP]> = LazyLock::new(|| {
    std::array::from_fn(|i| {
        let a = FRAC_PI_2 * (i as f64 + 0.5) / LAP as f64;
        (FRAC_PI_2 * a.sin().powi(2)).sin() as f32
    })
});

#[derive(Clone)]
struct Channel {
    tail: [f32; LAP],
    delayed: [f32; 1024],
    next: usize,
    previous: f32,
}

impl Default for Channel {
    fn default() -> Self {
        Self {
            tail: [0.; LAP],
            delayed: [0.; 1024],
            next: 0,
            previous: 0.0,
        }
    }
}

impl Channel {
    fn overlap_add(&mut self, bins: &[f32], step: usize, out: &mut [f32]) {
        let n = out.len();
        let mut temp = [0.; 960];
        let d = &mut temp[..n];
        dct_iv(bins, step, d);
        // Fold the DCT-IV into its odd/even extensions. Only the central
        // N + 120 samples of the 2N transform have non-zero window weights.
        let half = LAP / 2;
        for (t, y) in out.iter_mut().enumerate() {
            let sample = if t < half {
                d[n - half + t]
            } else {
                -d[n + half - 1 - t]
            };
            *y = if t < LAP {
                sample * WINDOW[t] + self.tail[t]
            } else {
                sample
            };
        }
        for (t, y) in self.tail.iter_mut().enumerate() {
            let index = if t < half { half - 1 - t } else { t - half };
            *y = -d[index] * WINDOW[LAP - 1 - t];
        }
    }

    fn feedback(&self, config: Option<CeltPostFilter>) -> f32 {
        let Some(p) = config else {
            return 0.;
        };
        let [a, b, c] = TAPS[p.tapset as usize];
        let center = self.next + 1024 - usize::from(p.period);
        let x = |i: usize| self.delayed[i & 1023];
        let terms = a * x(center)
            + b * (x(center - 1) + x(center + 1))
            + c * (x(center - 2) + x(center + 2));
        terms * (p.gain / 4096.)
    }

    fn filter(&mut self, t: usize, sample: f32, pitch: &[Option<CeltPostFilter>; 3]) -> f32 {
        let step = (t / LAP).min(2);
        let mut y = self.feedback(pitch[step]);
        if step < 2 && pitch[step] != pitch[step + 1] {
            let w = WINDOW[t % LAP];
            y += w * w * (self.feedback(pitch[step + 1]) - y);
        }
        y += sample;
        self.delayed[self.next] = y;
        self.next = (self.next + 1) & 1023;
        self.previous = y + (27853. / 32768.) * self.previous;
        self.previous
    }
}

#[derive(Clone, Default)]
pub(super) struct Synthesis {
    channels: [Channel; 2],
    pitch: [Option<CeltPostFilter>; 2],
}

impl Synthesis {
    pub fn render(
        &mut self,
        g: Geometry,
        output_channels: usize,
        transient: bool,
        post: Option<CeltPostFilter>,
        bins: &[Vec<f32>; 2],
    ) -> Vec<f32> {
        let n = g.samples();
        let mut output = vec![0.; n * output_channels];
        let blocks = if transient { 1 << g.lm } else { 1 };
        let pitch = [self.pitch[0], self.pitch[1], post];
        // Mix in the frequency domain. Each output channel retains its
        // own overlap and filter history across changes of the TOC bit.
        let mut mono = [0.; 960];
        let downmix = g.channels == 2 && output_channels == 1;
        if downmix {
            for ((x, a), b) in mono.iter_mut().zip(&bins[0]).zip(&bins[1]) {
                *x = (a + b) * 0.5;
            }
        }
        for ch in 0..output_channels {
            let spectrum = if downmix {
                &mono[..n]
            } else {
                &bins[ch.min(g.channels - 1)][..]
            };
            let channel = &mut self.channels[ch];
            let mut samples = [0.; 960];
            for (b, block) in samples[..n].chunks_exact_mut(n / blocks).enumerate() {
                channel.overlap_add(&spectrum[b..], blocks, block);
            }
            for (t, &x) in samples[..n].iter().enumerate() {
                output[output_channels * t + ch] = channel.filter(t, x, &pitch);
            }
        }
        self.pitch = [if n == LAP { self.pitch[1] } else { post }, post];
        output
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inverse_transform_matches_definition_and_preserves_window_power() {
        for (&a, &b) in WINDOW.iter().zip(WINDOW.iter().rev()) {
            assert!((a * a + b * b - 1.).abs() < 2e-7);
        }
        for n in [120, 240, 480, 960] {
            let x: Vec<f32> = (0..n)
                .map(|i| ((i * 97 % 137) as f32 - 68.) / 68.)
                .collect();
            let mut actual = vec![0.; n];
            dct_iv(&x, 1, &mut actual);
            for i in [0, 1, n / 2 - 1, n / 2, n - 2, n - 1] {
                let expected = x
                    .iter()
                    .enumerate()
                    .map(|(k, &v)| {
                        let angle =
                            std::f64::consts::PI * (k as f64 + 0.5) * (i as f64 + 0.5) / n as f64;
                        f64::from(v) * angle.cos()
                    })
                    .sum::<f64>();
                assert!((expected - f64::from(actual[i])).abs() < 5e-5);
            }
        }
    }
}
