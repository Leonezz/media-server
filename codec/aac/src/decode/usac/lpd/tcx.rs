//! Transform-coded excitation, ISO/IEC 23003-3:2020 §7.15.
//! Spectral lines stay in natural order. The DCT-IV is folded directly
//! into the pending half-frame and the new samples, in 16-bit units.
use super::{Noise, filterbank, synthesis};
use crate::usac_frame::{LineSpectrum, SpectralWindow, TcxHeader};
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

fn deemphasize(lines: &mut [f32]) {
    let end = lines.len() / 4;
    let (groups, rest) = lines[..end].as_chunks_mut::<GROUP>();
    debug_assert!(rest.is_empty());
    let peak = groups
        .iter()
        .map(|g| energy(g))
        .fold(ENERGY_FLOOR, f64::max);
    let mut gain: f64 = 0.1;
    for group in groups {
        gain = gain.max((energy(group) / peak).sqrt());
        for v in group {
            *v *= gain as f32;
        }
    }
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

pub(super) struct Transform {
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
        deemphasize(&mut shaped);
        // The normalization energy is taken before frequency-domain
        // shaping. Cancel the transform length against the inverse scale.
        let scale = synthesis::gain(header.global_gain) / energy(&shaped).sqrt();
        let gain = scale * shaped.len() as f64;
        shape(&mut shaped, core_samples / 16, from, to);
        let folded = filterbank::dct_iv(&shaped, scale);
        Self {
            folded,
            shaped,
            gain,
        }
    }

    /// The left flank of the new block is odd about the boundary. The
    /// outgoing flank is even. Each pair needs just one plane rotation.
    pub(super) fn overlap(&self, signal: &mut Vec<f32>, length: usize) {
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

pub(super) fn finish(pending: &[f32], block: &mut [f32], short: bool) {
    let length = crate::usac_frame::FacData::length(block.len(), short);
    let start = pending.len() - length;
    for (dest, &v) in block.iter_mut().zip(&pending[..start]) {
        *dest = v / filterbank::PCM_SCALE as f32;
    }
    let tail = &pending[start..];
    for (i, &v) in tail.iter().chain(tail.iter().rev()).enumerate() {
        block[start + i] += (v / filterbank::PCM_SCALE as f32)
            * filterbank::sine_slope(2 * length, 2 * length - 1 - i);
    }
}
