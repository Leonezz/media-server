//! §4.6.18.4. Complex analysis and synthesis quadrature mirror banks.
//! The modulation matrices factor into a positive-sign FFT and two
//! rotations. The LC inverse transform uses the same FFT.

use std::{f64::consts::PI, sync::OnceLock};

use num::complex::Complex64 as C;

use super::{super::filterbank::Fourier, tables::prototype};

pub(super) type Row = [C; 64];
pub(super) const SILENCE: Row = [C::new(0., 0.); 64];

struct Plan {
    fft: Fourier,
    rotate: Vec<C>,
    analysis: Vec<C>,
    synthesis: Vec<C>,
}

impl Plan {
    fn new(size: usize) -> Self {
        let unit = PI / size as f64;
        Self {
            fft: Fourier::new(size),
            rotate: (0..size)
                .map(|n| C::from_polar(1., n as f64 * unit))
                .collect(),
            analysis: (0..32)
                .map(|k| C::from_polar(2., -0.5 * (k as f64 + 0.5) * unit))
                .collect(),
            synthesis: (0..size / 2)
                .map(|k| C::from_polar(1. / 64., -255. * PI * (k as f64 + 0.5) / 128.))
                .collect(),
        }
    }

    fn bank(size: usize) -> &'static Self {
        static SMALL: OnceLock<Plan> = OnceLock::new();
        static LARGE: OnceLock<Plan> = OnceLock::new();
        let bank = if size == 64 { &SMALL } else { &LARGE };
        bank.get_or_init(|| Self::new(size))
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
    /// The eight delayed rows precede this block. Retain only the low
    /// bands selected by the header active when the samples were decoded.
    pub fn split(&mut self, pcm: &[f32], channels: usize, channel: usize, kx: usize) -> Vec<Row> {
        let plan = Plan::bank(64);
        let mut rows = Vec::with_capacity(8 + pcm.len() / (32 * channels));
        rows.extend_from_slice(&self.delayed);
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
                    sum += x[j] * prototype(2 * j);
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
        self.delayed.copy_from_slice(&rows[rows.len() - 8..]);
        rows
    }
}

#[derive(Default, Clone)]
pub(super) struct Synthesis {
    history: Vec<f64>,
}

impl Synthesis {
    pub fn join(&mut self, rows: &[Row], double: bool) -> Vec<f32> {
        let n = if double { 64 } else { 32 };
        let size = 2 * n;
        let plan = Plan::bank(size);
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
                    sum += v[pos] * prototype(part * 64 + k * (64 / n));
                }
                output.push((sum / 32768.) as f32);
            }
        }
        output
    }
}
