use crate::DecodedAudioChunk;
use analyzer_core::FrameId;
use std::ops::Range;
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioSpan {
    pub frame_id: FrameId,
    /// Offset into the original access unit when its leading samples were
    /// clipped by the time window or by an overlapping frame.
    pub first_sample: usize,
    /// Half-open sample range per channel, relative to the start of this context.
    pub samples: Range<usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AudioChannelPlot {
    /// Signed extrema in equal per-channel time intervals, at most 8192.
    pub waveform: Vec<(f32, f32)>,
    /// Column-major, DC to Nyquist, 0..255 representing −96..0 dBFS.
    /// Each column contains the peak of all overlapping Hann windows.
    pub spectrogram: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AudioContext {
    pub start_us: i64,
    /// Interleaved samples. Only positions covered by spans were decoded.
    pub pcm: DecodedAudioChunk,
    pub spans: Vec<AudioSpan>,
    /// Separate channel planes share a single sample clock. The view can
    /// pool them for a heat map without losing the individual measurements.
    pub channels: Vec<AudioChannelPlot>,
    pub columns: usize,
    pub bins: usize,
    pub skipped: usize,
}

impl AudioContext {
    pub fn samples(&self) -> usize {
        self.pcm
            .samples
            .len()
            .checked_div(usize::from(self.pcm.channels))
            .unwrap_or(0)
    }

    pub fn frame_at(&self, sample: usize) -> Option<FrameId> {
        self.frame_sample(sample).map(|(frame, _)| frame)
    }

    pub fn frame_sample(&self, sample: usize) -> Option<(FrameId, usize)> {
        let i = self
            .spans
            .partition_point(|span| span.samples.end <= sample);
        self.spans
            .get(i)
            .filter(|span| span.samples.contains(&sample))
            .map(|span| {
                (
                    span.frame_id,
                    span.first_sample + (sample - span.samples.start),
                )
            })
    }

    /// RMS of just the retained part of a frame. The interval never
    /// includes the synthetic samples used for playback across a gap.
    pub fn span_rms(&self, id: FrameId, channel: usize) -> Option<f32> {
        let range = self.span(id)?;
        let stride = usize::from(self.pcm.channels);
        if channel >= stride || range.is_empty() || range.end > self.samples() {
            return None;
        }
        let sum: f64 = self.pcm.samples[range.start * stride..range.end * stride]
            .chunks_exact(stride)
            .map(|s| f64::from(s[channel]).powi(2))
            .sum();
        Some((sum / range.len() as f64).sqrt() as f32)
    }

    pub fn frequency_hz(&self, bin: usize) -> Option<f64> {
        if self.bins < 2 || bin >= self.bins || self.pcm.sample_rate == 0 {
            return None;
        }
        Some(bin as f64 * f64::from(self.pcm.sample_rate) / (2. * (self.bins - 1) as f64))
    }

    /// Return the measured column containing this sample, never the
    /// transport padding in a gap. Invert floor(i * samples / columns)
    /// exactly, including the short columns at non-integer boundaries.
    pub fn spectrum_at(&self, sample: usize, channel: usize) -> Option<&[u8]> {
        self.frame_at(sample)?;
        let count = self.samples();
        if sample >= count || self.columns == 0 || self.bins == 0 {
            return None;
        }
        let index = ((sample as u64 + 1) * self.columns as u64 - 1) / count as u64;
        let offset = (index as usize).checked_mul(self.bins)?;
        self.channels
            .get(channel)?
            .spectrogram
            .get(offset..offset.checked_add(self.bins)?)
    }

    pub fn span(&self, id: FrameId) -> Option<Range<usize>> {
        let i = self.spans.binary_search_by_key(&id, |s| s.frame_id).ok()?;
        Some(self.spans[i].samples.clone())
    }
}
