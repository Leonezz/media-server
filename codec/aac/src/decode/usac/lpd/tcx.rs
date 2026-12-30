//! Transform-coded excitation, ISO/IEC 23003-3:2020 §7.15.
//! Spectral lines stay in natural order. The DCT-IV is folded directly
//! into the pending half-frame and the new samples, in 16-bit units.
use super::{Noise, filterbank, synthesis};
use crate::usac_frame::{AvqIndex, LineSpectrum, LpCoefficients, SpectralWindow, TcxHeader};
use num::complex::Complex64;
use std::f64::consts::PI;

const GROUP: usize = 8;
const ENERGY_FLOOR: f64 = 0.01;

fn fill(lines: &mut [f32], factor: u8, noise: &mut Noise) {
    let start = lines.len() / 6;
    let level = f32::from(8 - factor) / 16.;
    // Groups begin at the noise boundary, even if it is unaligned.
    // The final partial group consumes only as many signs as it needs.
    for group in lines[start..].chunks_mut(GROUP) {
        if group.iter().all(|&v| v == 0.) {
            for v in group {
                *v = noise.sample(level);
            }
        }
    }
}

fn energy(lines: &[f32]) -> f64 {
    ENERGY_FLOOR + lines.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>()
}

fn deemphasize(lines: &mut [f32]) -> Vec<f32> {
    let end = lines.len() / 4;
    let (groups, rest) = lines[..end].as_chunks_mut::<GROUP>();
    debug_assert!(rest.is_empty());
    let peak = groups
        .iter()
        .map(|g| energy(g))
        .fold(ENERGY_FLOOR, f64::max);
    let mut gain: f64 = 0.1;
    let mut gains = Vec::with_capacity(groups.len());
    for group in groups {
        gain = gain.max((energy(group) / peak).sqrt());
        gains.push(gain as f32);
        for v in group {
            *v *= gain as f32;
        }
    }
    gains
}

/// Magnitude of the weighted prediction polynomial at the centre of
/// each FDNS band. The response grid follows the core clock geometry,
/// independently of how many divisions this transform occupies.
fn response(boundary: LineSpectrum, bands: usize) -> impl Iterator<Item = f64> {
    let taps = synthesis::weighted(&boundary.lp_filter());
    (0..bands).map(move |i| {
        let z = Complex64::from_polar(1., PI * (i as f64 + 0.5) / bands as f64);
        let tail = taps
            .iter()
            .rev()
            .fold(Complex64::default(), |p, &a| p * z + a);
        (tail * z + 1.).norm()
    })
}

fn shape(lines: &mut [f32], bands: usize, from: LineSpectrum, to: LineSpectrum) {
    let mut last = 0.;
    let width = lines.len() / bands;
    for (group, (a, b)) in lines
        .chunks_exact_mut(width)
        .zip(response(from, bands).zip(response(to, bands)))
    {
        // Write the harmonic mean and feedback in terms of the two
        // magnitudes rather than their reciprocals.
        let scale = 2. / (a + b);
        let feedback = (a - b) / (a + b);
        for v in group {
            last = scale * f64::from(*v) + feedback * last;
            *v = last as f32;
        }
    }
}

/// §7.16. LPD FAC has no explicit gain. The adjoining transform
/// supplies the gain and the low-frequency weighting in either direction.
pub(super) struct Overlap {
    scale: f64,
    emphasis: Vec<f32>,
    // After speech, a short TCX has no flat portion to receive the
    // zero-input response of the FAC filter. It belongs to the output
    // timeline, never to the symmetric IMDCT flank.
    response: Vec<f32>,
}

impl Overlap {
    fn lines(&self, indices: &[AvqIndex]) -> Vec<f32> {
        let mut lines = synthesis::fac_lines(indices);
        // Only the first quarter is weighted. Map each FAC line to
        // the low-frequency group at the same normalized TCX frequency.
        let low = lines.len() / 4;
        for (i, value) in lines[..low].iter_mut().enumerate() {
            *value *= self.emphasis[i * self.emphasis.len() / low];
        }
        lines
    }

    pub(super) fn begin(
        &mut self,
        signal: &mut [f32],
        indices: &[AvqIndex],
        filter: &LpCoefficients,
    ) {
        let lines = self.lines(indices);
        let length = lines.len();
        let ready = (signal.len() - length).min(2 * length);
        self.response.resize(2 * length - ready, 0.);
        let output = signal[..ready].iter_mut().chain(&mut self.response);
        synthesis::correct(output, &lines, self.scale, filter);
    }

    /// Add the response once, after windowing and before prediction.
    pub(super) fn add_response(&self, past: &mut [f32]) {
        let start = past.len() - self.response.len();
        for (sample, tail) in past[start..].iter_mut().zip(&self.response) {
            *sample += tail;
        }
    }

    /// Close the delayed TCX overlap when returning to an FD window.
    pub(super) fn finish(&self, pending: &[f32], block: &mut [f32], short: bool) {
        let length = crate::usac_frame::FacData::length(block.len(), short);
        let start = pending.len() - length;
        for v in &mut block[start..] {
            *v *= filterbank::PCM_SCALE as f32;
        }
        block[..start].copy_from_slice(&pending[..start]);
        let tail = &pending[start..];
        for (i, &v) in tail.iter().chain(tail.iter().rev()).enumerate() {
            block[start + i] += v * filterbank::sine_slope(2 * length, 2 * length - 1 - i);
        }
        self.add_response(&mut block[..pending.len()]);
    }

    /// Finalize only the outgoing flank. The next block is speech
    /// and does not contribute a second transform here.
    pub(super) fn end(&self, flank: &mut [f32], fac: Option<&[AvqIndex]>, filter: &LpCoefficients) {
        let width = 2 * flank.len();
        for (i, sample) in flank.iter_mut().enumerate() {
            *sample *= filterbank::sine_slope(width, width - 1 - i);
        }
        self.add_response(flank);
        if let Some(fac) = fac {
            synthesis::correct(flank, &self.lines(fac), self.scale, filter);
        }
    }
}

pub(super) struct Transform {
    pub overlap: Overlap,
    folded: Vec<f32>,
    pub shaped: Vec<f32>,
    pub gain: f64,
}

impl Transform {
    pub(super) fn new(
        header: &TcxHeader,
        spectrum: &SpectralWindow,
        from: LineSpectrum,
        to: LineSpectrum,
        core_samples: usize,
        noise: &mut Noise,
    ) -> Self {
        let mut shaped: Vec<_> = spectrum.coefficients().map(|v| v as f32).collect();
        fill(&mut shaped, header.noise_factor, noise);
        let emphasis = deemphasize(&mut shaped);
        // The normalization energy is taken before frequency-domain
        // shaping. Cancel the transform length against the inverse scale.
        let scale = synthesis::gain(header.global_gain) / energy(&shaped).sqrt();
        let gain = scale * shaped.len() as f64;
        shape(&mut shaped, core_samples / 16, from, to);
        let folded = filterbank::dct_iv(&shaped, scale);
        let length = crate::usac_frame::FacData::length(core_samples, false);
        let overlap = Overlap {
            response: Vec::new(),
            scale: 0.5 * gain / ((length * shaped.len()) as f64).sqrt(),
            emphasis,
        };
        Self {
            overlap,
            folded,
            shaped,
            gain,
        }
    }

    /// Speech already occupies the left half of the transition.
    /// Apply the rising half-window to the new transform only.
    pub(super) fn after_speech(&self, signal: &mut Vec<f32>, length: usize) {
        let start = signal.len();
        signal.extend(self.folded.iter().rev().map(|x| -x));
        for (i, sample) in signal[start..start + length].iter_mut().enumerate() {
            *sample *= filterbank::sine_slope(2 * length, length + i);
        }
    }

    /// The left flank of the new block is odd about the boundary. The
    /// outgoing flank is even. Each pair needs just one plane rotation.
    pub(super) fn overlap_add<'a>(&self, signal: &'a mut Vec<f32>, length: usize) -> &'a mut [f32] {
        let n = self.folded.len();
        let start = signal.len() - length;
        signal.extend(self.folded.iter().rev().map(|x| -x));
        let (past, next) = signal[start..].split_at_mut(length);
        for (i, (old, new)) in past
            .iter_mut()
            .zip(next[..length].iter_mut().rev())
            .enumerate()
        {
            let rise = filterbank::sine_slope(2 * length, i);
            let fall = filterbank::sine_slope(2 * length, 2 * length - 1 - i);
            let v = self.folded[n - length + i];
            (*old, *new) = (*old * fall + v * rise, *old * rise - v * fall);
        }
        past
    }
}

/// Only the first rising flank of a short-window train changes at a
/// TCX boundary. Keep its internal overlaps exactly as synthesized.
pub(super) fn window(imdct: &[f32], block: &mut [f32], short: bool) {
    let n = block.len();
    let length = crate::usac_frame::FacData::length(n, short);
    let start = n / 2 - length;
    block[..start].fill(0.);
    if short {
        block[start..start + 2 * length].copy_from_slice(&imdct[..2 * length]);
    } else {
        block[start..].copy_from_slice(&imdct[start..n]);
    }
    for (i, sample) in block[start..start + 2 * length].iter_mut().enumerate() {
        *sample *= filterbank::sine_slope(2 * length, i);
    }
}
