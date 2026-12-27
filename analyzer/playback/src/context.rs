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
    /// A bin without measured samples is absent.
    pub waveform: Vec<Option<(f32, f32)>>,
    /// Column-major, DC to Nyquist, 0..255 representing −96..0 dBFS.
    /// Each column contains the peak of all overlapping Hann windows.
    pub spectrogram: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AudioContext {
    pub start_us: i64,
    /// Interleaved samples. Only positions covered by spans were decoded.
    pub pcm: DecodedAudioChunk,
    /// Ordered by frame and time. Each uninterrupted part of a frame owns a span.
    pub spans: Vec<AudioSpan>,
    /// Separate channel planes share a single sample clock. The view can
    /// pool them for a heat map without losing the individual measurements.
    pub channels: Vec<AudioChannelPlot>,
    pub columns: usize,
    pub bins: usize,
    pub skipped: usize,
}

/// Why a timed input has no measured signal. Offsets are bytes in
/// the demuxed access unit, never inferred file offsets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GapSource {
    EmptyFrame {
        header: usize,
        index: usize,
    },
    ShortFrame {
        header: usize,
        index: usize,
        byte: usize,
    },
    LostPacket,
}

/// One missing input signal. Other signals contributing to the same
/// output may still be genuine audio. Ranges are per channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayoutGap {
    pub stream: usize,
    pub outputs: crate::AudioChannels,
    pub source: GapSource,
    pub samples: Range<usize>,
    /// The synthesized prefix, if any. The remaining part is unavailable.
    pub synthesized: Option<Range<usize>>,
}

/// Untrimmed, interleaved audio for the listening device only. A separate
/// measured context owns all analysis and export sample values.
pub struct PlayoutChunk {
    pub sample_rate: u32,
    pub layout: crate::ChannelLayout,
    pub samples: Vec<f32>,
    pub gaps: Vec<PlayoutGap>,
}

impl PlayoutChunk {
    pub fn valid(&self) -> bool {
        let width = self.layout.len();
        if self.sample_rate == 0
            || width == 0
            || self.samples.is_empty()
            || !self.samples.len().is_multiple_of(width)
        {
            return false;
        }
        let frames = self.samples.len() / width;
        self.gaps.iter().all(|gap| {
            !gap.samples.is_empty()
                && gap.samples.end <= frames
                && gap.outputs.valid_for(width)
                && !matches!(
                    gap.outputs,
                    crate::AudioChannels::Unmapped | crate::AudioChannels::Unknown
                )
                && gap.synthesized.as_ref().is_none_or(|r| {
                    !r.is_empty()
                        && r.start == gap.samples.start
                        && r.end <= gap.samples.end
                        && !matches!(gap.source, GapSource::ShortFrame { .. })
                })
        })
    }
}

/// Linear, relative to full scale. Both statistics cover exactly the same
/// sample ranges, excluding any padding for missing audio.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpanLevels {
    pub peak: f32,
    pub rms: f32,
}

impl AudioContext {
    pub fn samples(&self) -> usize {
        self.pcm
            .samples
            .len()
            .checked_div(self.pcm.layout.len())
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

    /// Levels of just the retained part of a frame. The interval never
    /// includes the synthetic samples used for playback across a gap.
    pub fn span_levels(&self, id: FrameId, channel: usize) -> Option<SpanLevels> {
        let stride = self.pcm.layout.len();
        if channel >= stride {
            return None;
        }
        let mut peak = 0_f32;
        let mut sum = 0.;
        let mut count = 0;
        for span in self.frame_spans(id) {
            let range = &span.samples;
            if range.end > self.samples() || range.is_empty() {
                return None;
            }
            count += range.len();
            for sample in
                self.pcm.samples[range.start * stride..range.end * stride].chunks_exact(stride)
            {
                let value = sample[channel];
                if !value.is_finite() {
                    return None;
                }
                peak = peak.max(value.abs());
                sum += f64::from(value).powi(2);
            }
        }
        (count > 0).then(|| SpanLevels {
            peak,
            rms: (sum / count as f64).sqrt() as f32,
        })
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

    pub fn frame_spans(&self, id: FrameId) -> &[AudioSpan] {
        let start = self.spans.partition_point(|s| s.frame_id < id);
        let end = self.spans.partition_point(|s| s.frame_id <= id);
        &self.spans[start..end]
    }

    /// Display extent, including any internal gaps. Use `frame_spans` for measurements.
    pub fn span(&self, id: FrameId) -> Option<Range<usize>> {
        let spans = self.frame_spans(id);
        Some(spans.first()?.samples.start..spans.last()?.samples.end)
    }

    /// Reverse `frame_sample` after clipping and removal of missing intervals.
    pub fn context_sample(&self, id: FrameId, local: usize) -> Option<usize> {
        let spans = self.frame_spans(id);
        let i = spans.partition_point(|span| span.first_sample <= local);
        let span = spans.get(i.checked_sub(1)?)?;
        let at = span.samples.start.checked_add(local - span.first_sample)?;
        (span.samples.contains(&at) && at < self.samples()).then_some(at)
    }
}
