//! Single-frame amplitude spectrum, computed on the decode worker.
use std::f32::consts::TAU;

use symphonia_core::dsp::{complex::Complex, fft::Fft};

use crate::DecodedAudioChunk;

pub(crate) const MAX_WINDOW: usize = 8192;

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Spectrum {
    /// One-sided linear amplitude, from DC through Nyquist. A bin-centered
    /// full-scale sine has magnitude 1, independent of the frame length.
    pub magnitudes: Vec<f32>,
    pub bin_hz: f32,
    /// Strongest AC component above the display floor, interpolated between bins.
    pub peak_hz: Option<f32>,
}

/// Reuse the window, transform and scratch buffer across channels in a frame.
pub struct SpectrumAnalyzer {
    window: Vec<f32>,
    transform: Fft,
    buffer: Vec<Complex<f32>>,
}

impl SpectrumAnalyzer {
    pub fn new(frames: usize) -> Self {
        // AAC-LC has 1024 samples, Opus at most 5760. Bound allocations for
        // arbitrary PCM supplied through the public analysis API as well.
        let len = frames.min(MAX_WINDOW);
        let size = len.next_power_of_two().max(4);
        let window = (0..len)
            .map(|i| 0.5 - 0.5 * (TAU * i as f32 / len as f32).cos())
            .collect();
        Self {
            window,
            transform: Fft::new(size),
            buffer: vec![Complex::default(); size],
        }
    }

    pub fn measure(&mut self, audio: &DecodedAudioChunk, channel: usize) -> Spectrum {
        let len = self.window.len();
        if len < 4 || audio.sample_rate == 0 {
            return Spectrum::default();
        }
        let stride = audio.layout.len();
        let run = audio.spectrum_samples();
        if channel >= stride || run.len() < len {
            return Spectrum::default();
        }
        let samples = audio.samples[run.start * stride..]
            .iter()
            .skip(channel)
            .step_by(stride)
            .take(len);
        // Remove DC before windowing so a constant offset cannot invent a tone.
        let mean = (samples.clone().map(|s| f64::from(*s)).sum::<f64>() / len as f64) as f32;
        self.buffer.fill(Complex::default());
        for ((dst, sample), weight) in self.buffer.iter_mut().zip(samples).zip(&self.window) {
            dst.re = (*sample - mean) * weight;
        }
        self.transform.fft_inplace(&mut self.buffer);

        let nyquist = self.buffer.len() / 2;
        let bin_hz = audio.sample_rate as f32 / self.buffer.len() as f32;
        // The periodic Hann window sums to len / 2. Only interior bins have
        // a conjugate partner. Zero padding does not change the amplitude scale.
        let scale = 2. / len as f32;
        let mut magnitudes: Vec<_> = self.buffer[..=nyquist]
            .iter()
            .map(|v| v.norm() * scale * 2.)
            .collect();
        magnitudes[0] = mean.abs();
        magnitudes[nyquist] *= 0.5;

        let peak_hz = dominant_bin(&magnitudes).map(|bin| bin * bin_hz);
        Spectrum {
            magnitudes,
            bin_hz,
            peak_hz,
        }
    }
}

fn dominant_bin(bins: &[f32]) -> Option<f32> {
    let (i, &peak) = bins
        .iter()
        .enumerate()
        .skip(1)
        .max_by(|a, b| a.1.total_cmp(b.1))?;
    if !peak.is_finite() || peak < 10.0_f32.powf(-96. / 20.) {
        return None;
    }
    // Fit a parabola in log magnitude only around an interior peak.
    let mut offset = 0.;
    if i > 1 && i + 1 < bins.len() {
        let left = bins[i - 1].max(f32::MIN_POSITIVE).ln();
        let right = bins[i + 1].max(f32::MIN_POSITIVE).ln();
        let curvature = left - 2. * peak.ln() + right;
        if curvature < 0. {
            offset = (0.5 * (left - right) / curvature).clamp(-0.5, 0.5);
        }
    }
    Some(i as f32 + offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calibrated_stereo_peak_and_nyquist() {
        let samples = (0..1024)
            .flat_map(|i| {
                [
                    0.5 * (TAU * 8. * i as f32 / 1024.).sin(),
                    if i % 2 == 0 { 0.25 } else { -0.25 },
                ]
            })
            .collect();
        let analysis = DecodedAudioChunk {
            gaps: Vec::new(),
            sample_rate: 48_000,
            layout: crate::ChannelLayout::stereo(),
            probe: None,
            samples,
        }
        .analysis();
        let left = &analysis.channels[0].spectrum;
        let right = &analysis.channels[1].spectrum;
        assert_eq!(left.magnitudes.len(), 513);
        assert_eq!(left.bin_hz, 46.875);
        assert!((left.magnitudes[8] - 0.5).abs() < 1e-5);
        assert!((left.peak_hz.unwrap() - 375.).abs() < 0.1);
        assert!((right.magnitudes[512] - 0.25).abs() < 1e-5);
        assert_eq!(right.peak_hz, Some(24_000.));
    }

    #[test]
    fn opus_lengths_keep_their_rate_and_do_not_reuse_pcm_between_channels() {
        for len in [120, 960, 5760] {
            let samples = (0..len)
                .flat_map(|i| [(TAU * 1500. * i as f32 / 48000.).sin(), 0.125])
                .collect();
            let result = DecodedAudioChunk {
                gaps: Vec::new(),
                sample_rate: 48_000,
                layout: crate::ChannelLayout::stereo(),
                probe: None,
                samples,
            }
            .analysis();
            let left = &result.channels[0].spectrum;
            let right = &result.channels[1].spectrum;
            assert!((left.peak_hz.unwrap() - 1500.).abs() < left.bin_hz * 0.05);
            assert!((left.magnitudes.iter().copied().fold(0., f32::max) - 1.).abs() < 0.03);
            assert_eq!(right.magnitudes[0], 0.125);
            assert_eq!(right.peak_hz, None);
            assert_eq!(left.bin_hz * (left.magnitudes.len() - 1) as f32, 24_000.);
        }
    }

    #[test]
    fn missing_intervals_preserve_coordinates_but_never_enter_measurements() {
        let mut audio = DecodedAudioChunk {
            sample_rate: 48_000,
            layout: crate::ChannelLayout::stereo(),
            probe: None,
            // Non-zero placeholders make accidental measurement obvious.
            samples: vec![9.; 16 * 2],
            gaps: vec![0..2, 4..6, 6..8],
        };
        for n in [2_usize, 3].into_iter().chain(8..16) {
            audio.samples[n * 2] = if n.is_multiple_of(2) { 0.5 } else { -0.5 };
            audio.samples[n * 2 + 1] = 0.;
        }
        assert!(audio.valid_gaps());
        let result = audio.analysis();
        assert_eq!(result.samples_per_channel, 16);
        assert_eq!(result.spectrum_samples, 8..16);
        assert_eq!(result.sample(0, 0), None);
        assert_eq!(result.sample(0, 2), Some(0.5));
        assert_eq!(result.sample(0, 3), Some(-0.5));
        assert_eq!(result.sample(1, 7), None);
        assert_eq!(result.sample(1, 8), Some(0.));
        assert_eq!(result.sample(2, 8), None);
        assert_eq!(result.sample(0, 16), None);
        assert_eq!(result.channels[0].rms, 0.5);
        assert_eq!(result.channels[0].peak, 0.5);
        let reference = DecodedAudioChunk {
            gaps: Vec::new(),
            samples: audio.samples[8 * 2..].to_vec(),
            ..audio.clone()
        }
        .analysis();
        assert_eq!(result.channels[0].spectrum, reference.channels[0].spectrum);
        assert!((result.channels[0].spectrum.magnitudes[4] - 0.5).abs() < 1e-6);
        assert_eq!(result.channels[1].rms, 0.);
        assert_eq!(result.channels[1].spectrum.peak_hz, None);
        assert_eq!(
            audio.peak_envelope(4),
            [Some(0.5), None, Some(0.5), Some(0.5)]
        );
        for bad in [
            vec![2..3, 1..2],
            vec![2..4, 3..6],
            vec![0..2, 4..4],
            vec![0..2, 14..17],
        ] {
            audio.gaps = bad;
            assert!(!audio.valid_gaps());
        }
    }

    #[test]
    fn silence_and_empty_input_have_no_frequency_peak() {
        for len in [0, 1, 1024] {
            let audio = DecodedAudioChunk {
                gaps: Vec::new(),
                sample_rate: 44100,
                layout: crate::ChannelLayout::mono(),
                probe: None,
                samples: vec![0.; len],
            };
            let result = audio.analysis();
            assert_eq!(result.channels[0].spectrum.peak_hz, None);
            assert!(
                result.channels[0]
                    .spectrum
                    .magnitudes
                    .iter()
                    .all(|&x| x == 0.)
            );
        }
    }
}
