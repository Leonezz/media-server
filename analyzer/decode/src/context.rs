//! A bounded PCM timeline and its multiframe waveform and spectrogram.
use std::{
    ops::Range,
    sync::atomic::{AtomicBool, Ordering},
};

use analyzer_core::{AnalysisSession, CodecKind, FrameId, FrameKind, MediaFrame, TrackId};
use yams_diagnostics::{
    ContextError, Diagnostic, Reason, ResultExt, find_source, frame, reason, with_context,
};

use crate::{
    AudioDecoder, DecodeError, DecodedAudioChunk, SessionAudioDecoder, spectrum::SpectrumAnalyzer,
};

const FFT_SIZE: usize = 1024;
const MAX_COLUMNS: usize = 2048;
const MAX_WAVEFORM_BINS: usize = 8192;
// 30 seconds of the shortest supported Opus packets (2.5 ms) take 12,000
// entries. Bound work even for broken clocks or streams full of config tags.
const MAX_TRACK_ENTRIES: usize = 16_384;

#[with_context]
#[derive(Debug, thiserror::Error)]
pub enum AudioContextError {
    #[error("Audio context cancelled")]
    Cancelled,
    #[error("Missing audio frame #{}", .0.0)]
    MissingFrame(FrameId),
    #[error("Select an audio frame for context")]
    NotAudio(FrameId),
    #[error("No audio decoder for the codec of frame #{}", .0.0)]
    UnsupportedCodec(FrameId),
    #[error("Audio context must be 1, 5, 10 or 30 seconds (requested {0})")]
    InvalidDuration(u32),
    #[error("Audio frame #{} is missing from track #{}", .frame.0, .track.0)]
    MissingTrackEntry { frame: FrameId, track: TrackId },
    #[error("Unsupported PCM layout at frame #{} ({sample_rate} Hz, {channels} channels)", .frame.0)]
    UnsupportedPcm {
        frame: FrameId,
        sample_rate: u32,
        channels: u16,
    },
    #[error("No audible samples in the window around frame #{}", .0.0)]
    NoSamples(FrameId),
    #[context]
    #[error("No decodable audio in this window · {}", decode_detail(.0))]
    Decode,
}

fn decode_detail(source: &ContextError) -> &dyn std::fmt::Display {
    match find_source::<DecodeError>(source) {
        Some(error) => error,
        None => &"Audio decoding failed",
    }
}

impl Diagnostic for AudioContextError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Cancelled => reason!("audio.context.cancelled"),
            Self::MissingFrame(id) => reason!("audio.frame_not_found", frame_id = id.0),
            Self::NotAudio(id) => reason!("audio.context.not_audio", frame_id = id.0),
            Self::UnsupportedCodec(id) => reason!("audio.unsupported", frame_id = id.0),
            Self::InvalidDuration(seconds) => reason!("audio.context.duration", seconds = *seconds),
            Self::MissingTrackEntry { frame, track } => {
                reason!(
                    "audio.context.track",
                    frame_id = frame.0,
                    track_id = track.0
                )
            }
            Self::UnsupportedPcm {
                frame,
                sample_rate,
                channels,
            } => reason!(
                "audio.context.pcm",
                frame_id = frame.0,
                sample_rate = *sample_rate,
                channels = *channels
            ),
            Self::NoSamples(id) => reason!("audio.context.no_samples", selected = id.0),
            Self::Decode(error) => error.diagnostic_or("audio.context.decode"),
        })
    }
}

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

fn check_cancelled(flag: &AtomicBool) -> Result<(), AudioContextError> {
    if flag.load(Ordering::Relaxed) {
        Err(AudioContextError::Cancelled)
    } else {
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct Stamp {
    id: FrameId,
    us: i64,
    coarse: bool,
}

impl Stamp {
    fn new(session: &AnalysisSession, frame: &MediaFrame) -> Self {
        let clock = session.frame_time(frame.id);
        Self {
            id: frame.id,
            us: clock.map_or_else(|| frame.pts_ms.saturating_mul(1000), |t| t.micros()),
            coarse: clock.is_none_or(|t| t.denominator == 1000),
        }
    }
}

// Frame IDs, unlike PTS, are monotonic on a track. Stay on the selected side
// of clock resets rather than sorting unrelated epochs into the same window.
fn window(
    session: &AnalysisSession,
    selected: FrameId,
    seconds: u32,
    cancelled: &AtomicBool,
) -> Result<(Vec<Stamp>, Range<i64>), AudioContextError> {
    let frame = session
        .frame(selected)
        .ok_or(AudioContextError::MissingFrame(selected))?;
    if frame.kind != FrameKind::Audio {
        return Err(AudioContextError::NotAudio(selected));
    }
    if !matches!(frame.codec, CodecKind::Aac | CodecKind::Opus) {
        return Err(AudioContextError::UnsupportedCodec(selected));
    }
    if !matches!(seconds, 1 | 5 | 10 | 30) {
        return Err(AudioContextError::InvalidDuration(seconds));
    }
    let center = Stamp::new(session, frame);
    let width = i64::from(seconds) * 1_000_000;
    let earliest = center.us.saturating_sub(width);
    let ids = session.track_frames(frame.track_id);
    let at = ids.partition_point(|&id| id < selected);
    if ids.get(at) != Some(&selected) {
        return Err(AudioContextError::MissingTrackEntry {
            frame: selected,
            track: frame.track_id,
        });
    }
    let mut stamps = vec![center];
    for &id in ids.range(..at).rev().take(MAX_TRACK_ENTRIES) {
        check_cancelled(cancelled)?;
        let Some(f) = session.frame(id).filter(|f| f.kind == FrameKind::Audio) else {
            continue;
        };
        let stamp = Stamp::new(session, f);
        if f.codec != frame.codec || stamp.us >= stamps.last().unwrap().us {
            break;
        }
        // Include one packet straddling the left edge. The longest supported
        // packet is 1024 AAC samples at 7350 Hz (Opus tops out at 120 ms).
        if stamp.us < earliest.saturating_sub(140_000) {
            break;
        }
        stamps.push(stamp);
        if stamp.us <= earliest {
            break;
        }
    }
    stamps.reverse();
    // Near the start or end of a recording, borrow time from the other side
    // so a 5 s request still shows 5 s when the track is long enough.
    let mut start = center.us.saturating_sub(width / 2).max(stamps[0].us);
    let limit = start.saturating_add(width);
    let mut reached_limit = false;
    for &id in ids.range(at + 1..).take(MAX_TRACK_ENTRIES) {
        check_cancelled(cancelled)?;
        let Some(f) = session.frame(id).filter(|f| f.kind == FrameKind::Audio) else {
            continue;
        };
        let stamp = Stamp::new(session, f);
        if f.codec != frame.codec || stamp.us <= stamps.last().unwrap().us {
            break;
        }
        if stamp.us >= limit {
            reached_limit = true;
            break;
        }
        stamps.push(stamp);
    }
    if !reached_limit && start > stamps[0].us {
        let last = stamps.last().unwrap();
        // Indexed milliseconds cannot distinguish a 2.5 ms packet or the
        // fractional end of an AAC block. Probe just the final packet. On
        // failure keep the indexed bounds. The timeline decodes this packet
        // in sequence and owns its failure and skip count.
        check_cancelled(cancelled)?;
        if let Ok(chunk) = SessionAudioDecoder::default().decode_audio(session, last.id) {
            let samples = chunk.samples.len() / usize::from(chunk.channels);
            let end = session
                .mp4_record(last.id)
                .and_then(|r| r.audible_samples.as_ref())
                .map_or(samples, |r| r.end.min(samples));
            let duration = (end as i64 * 1_000_000) / i64::from(chunk.sample_rate);
            let end = last.us.saturating_add(duration).min(limit);
            start = end.saturating_sub(width).max(stamps[0].us);
        }
    }
    // Preserve a packet straddling the left edge for sample-accurate trimming.
    let skip = stamps.partition_point(|s| s.us <= start).saturating_sub(1);
    stamps.drain(..skip);
    Ok((stamps, start..start.saturating_add(width)))
}

// Convert absolute PTS differences, not rounded frame durations, to avoid
// accumulated clock drift even when 1024 samples do not fill whole milliseconds.
fn sample_offset(us: i64, start_us: i64, rate: u32) -> i64 {
    let ticks = (i128::from(us) - i128::from(start_us)) * i128::from(rate);
    ((ticks + ticks.signum() * 500_000) / 1_000_000) as i64
}

struct Timeline {
    start_us: i64,
    pcm: DecodedAudioChunk,
    spans: Vec<AudioSpan>,
    skipped: usize,
}

fn decode_window(
    session: &AnalysisSession,
    selected: FrameId,
    stamps: &[Stamp],
    bounds: Range<i64>,
    cancelled: &AtomicBool,
) -> Result<Timeline, AudioContextError> {
    let mut decoder = SessionAudioDecoder::default();
    let mut start_us = stamps[0].us.max(bounds.start);
    let mut spans: Vec<AudioSpan> = Vec::new();
    let mut pcm = DecodedAudioChunk {
        sample_rate: 0,
        channels: 0,
        samples: Vec::new(),
    };
    let mut skipped = 0;
    // The last gap determines display extent, independently of which error
    // best explains a failed selection. Retain at most one decoder cause.
    let mut last_gap = None;
    let mut failure = None;
    let mut last_length = 0;
    for &stamp in stamps {
        check_cancelled(cancelled)?;
        let chunk = match decoder.decode_audio(session, stamp.id) {
            Ok(chunk) => chunk,
            Err(err) => {
                last_gap = Some(stamp);
                if failure.is_none() || stamp.id == selected {
                    failure = Some((stamp.id, err));
                }
                skipped += 1;
                continue;
            }
        };
        if !(1..=96_000).contains(&chunk.sample_rate) || !(1..=2).contains(&chunk.channels) {
            return Err(AudioContextError::UnsupportedPcm {
                frame: stamp.id,
                sample_rate: chunk.sample_rate,
                channels: chunk.channels,
            });
        }
        // A context has a single native PCM layout. Keep just the format
        // epoch containing the selection, without resampling or upmixing.
        if pcm.sample_rate != chunk.sample_rate || pcm.channels != chunk.channels {
            if pcm.channels != 0 {
                if stamp.id > selected {
                    break;
                }
                start_us = stamp.us.max(bounds.start);
                spans.clear();
                pcm.samples.clear();
                skipped = 0;
                failure = None;
                last_gap = None;
            }
            pcm.sample_rate = chunk.sample_rate;
            pcm.channels = chunk.channels;
        }
        let stride = usize::from(pcm.channels);
        let rate = pcm.sample_rate;
        let length = chunk.samples.len() / stride;
        let audible = session
            .mp4_record(stamp.id)
            .and_then(|r| r.audible_samples.as_ref());
        let first_sample = audible.map_or(0, |r| r.start.min(length));
        let end_sample = audible.map_or(length, |r| r.end.min(length));
        if end_sample <= first_sample {
            // A priming packet has already warmed the decoder. It owns no playback span.
            last_gap = None;
            continue;
        }
        if audible.is_some() && pcm.samples.is_empty() && last_gap.is_none() {
            let first_us = stamp
                .us
                .saturating_add(first_sample as i64 * 1_000_000 / i64::from(rate));
            start_us = first_us.max(start_us).min(bounds.end);
        }
        let max_samples = sample_offset(bounds.end, start_us, rate).max(0) as usize;
        let written = pcm.samples.len() / stride;
        let mut offset = sample_offset(stamp.us, start_us, rate);
        // FLV's integer millisecond timestamps alternate between e.g. 21
        // and 22 ms for AAC. Snap rounding jitter only, never missing packets.
        if written > 0
            && last_gap.is_none()
            && stamp.coarse
            && offset.abs_diff(written as i64) < u64::from(rate.div_ceil(1000))
        {
            offset = written as i64;
        }
        last_gap = None;
        last_length = length;
        let end = (offset + end_sample as i64).max(0) as usize;
        let end = end.min(max_samples);
        let mut start = (offset + first_sample as i64).max(0) as usize;
        if start < written && stamp.id <= selected {
            // On an overlap give the selected frame priority. A later frame
            // can never consume samples that belong to the selection.
            pcm.samples.truncate(start * stride);
            while spans.last().is_some_and(|s| s.samples.start >= start) {
                spans.pop();
            }
            if let Some(span) = spans.last_mut() {
                span.samples.end = span.samples.end.min(start);
            }
        } else {
            start = start.max(written);
        }
        if start >= end {
            continue;
        }
        let first = (start as i64 - offset) as usize;
        pcm.samples.resize(start * stride, 0.);
        pcm.samples
            .extend_from_slice(&chunk.samples[first * stride..(first + end - start) * stride]);
        spans.push(AudioSpan {
            frame_id: stamp.id,
            first_sample: first,
            samples: start..end,
        });
    }
    if spans.is_empty() {
        let Some((failed, error)) = failure else {
            return Err(AudioContextError::NoSamples(selected));
        };
        return Err(error).ctx(AudioContextError::Decode, |e| {
            frame!(
                "audio.context.decode",
                selected = selected.0,
                failed = failed.0,
                skipped,
                start_us = bounds.start,
                end_us = bounds.end
            )
            .with_reason(e.diagnostic())
        });
    }
    // Keep an undecodable tail visible, including a damaged selection at EOF.
    // When its duration is unknown, use the preceding block length only for
    // the display extent. No span is created for the missing PCM.
    if let Some(last) = last_gap {
        let duration = session
            .frame(last.id)
            .filter(|f| f.codec != CodecKind::Aac) // ADTS duration_ms drops fractional samples.
            .and_then(|f| f.duration_ms)
            .filter(|&ms| ms > 0)
            .map_or(last_length as i64, |ms| {
                ms.min(140) * i64::from(pcm.sample_rate) / 1000
            });
        let end = (sample_offset(last.us, start_us, pcm.sample_rate) + duration)
            .min(sample_offset(bounds.end, start_us, pcm.sample_rate));
        let len = end.max(0) as usize * usize::from(pcm.channels);
        pcm.samples.resize(len.max(pcm.samples.len()), 0.);
    }
    Ok(Timeline {
        start_us,
        pcm,
        spans,
        skipped,
    })
}

// The intermediate product for a 30 s, 96 kHz window can exceed u32.
fn interval(index: usize, count: usize, samples: usize) -> Range<usize> {
    let edge = |i: usize| (i as u64 * samples as u64 / count as u64) as usize;
    edge(index)..edge(index + 1)
}

fn envelope(
    pcm: &DecodedAudioChunk,
    channel: usize,
    cancelled: &AtomicBool,
) -> Result<Vec<(f32, f32)>, AudioContextError> {
    let stride = usize::from(pcm.channels);
    let samples = pcm.samples.len() / stride;
    let bins = samples.min(MAX_WAVEFORM_BINS);
    let mut output = Vec::with_capacity(bins);
    for i in 0..bins {
        check_cancelled(cancelled)?;
        let range = interval(i, bins, samples);
        let values = pcm.samples[range.start * stride..range.end * stride].chunks_exact(stride);
        output.push(
            values.fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), v| {
                (lo.min(v[channel]), hi.max(v[channel]))
            }),
        );
    }
    Ok(output)
}

// Every STFT window can cross packet boundaries within a continuous run,
// but must be zero-padded at missing data and at either end of the context.
fn analyze_channels(
    pcm: &DecodedAudioChunk,
    spans: &[AudioSpan],
    cancelled: &AtomicBool,
) -> Result<(Vec<AudioChannelPlot>, usize, usize), AudioContextError> {
    let stride = usize::from(pcm.channels);
    let samples = pcm.samples.len() / stride;
    let columns = samples.div_ceil(64).min(MAX_COLUMNS);
    let bins = FFT_SIZE / 2 + 1;
    let mut channels = Vec::with_capacity(stride);
    for channel in 0..stride {
        channels.push(AudioChannelPlot {
            waveform: envelope(pcm, channel, cancelled)?,
            spectrogram: vec![0u8; columns * bins],
        });
    }
    let mut fft = SpectrumAnalyzer::new(FFT_SIZE);
    let mut block = DecodedAudioChunk {
        sample_rate: pcm.sample_rate,
        channels: pcm.channels,
        samples: vec![0.; FFT_SIZE * stride],
    };
    let mut runs: Vec<Range<usize>> = Vec::new();
    for span in spans {
        if let Some(run) = runs.last_mut()
            && run.end == span.samples.start
        {
            run.end = span.samples.end;
        } else {
            runs.push(span.samples.clone());
        }
    }
    let mut peaks = vec![[0_f32; FFT_SIZE / 2 + 1]; stride];
    let mut run_index = 0;
    for x in 0..columns {
        check_cancelled(cancelled)?;
        let column = interval(x, columns, samples);
        peaks.fill([0.; FFT_SIZE / 2 + 1]);
        while run_index < runs.len() && runs[run_index].end <= column.start {
            run_index += 1;
        }
        for run in runs[run_index..]
            .iter()
            .take_while(|r| r.start < column.end)
        {
            let start = run.start.max(column.start);
            let width = run.end.min(column.end) - start;
            // Large windows have multiple STFT slices per display column.
            // Limit the hop to half a Hann window so impulses aren't missed.
            let steps = width.div_ceil(FFT_SIZE / 2);
            for k in 0..steps {
                let center = start + (2 * k + 1) * width / (2 * steps);
                let left = center.saturating_sub(FFT_SIZE / 2).max(run.start);
                let right = (center + FFT_SIZE / 2).min(run.end);
                let pad = (FFT_SIZE / 2 - (center - left)) * stride;
                let data = &pcm.samples[left * stride..right * stride];
                block.samples[..pad].fill(0.);
                block.samples[pad..pad + data.len()].copy_from_slice(data);
                block.samples[pad + data.len()..].fill(0.);
                // Keep per-channel magnitudes so opposite phases cannot cancel.
                for (ch, maxima) in peaks.iter_mut().enumerate() {
                    let spectrum = fft.measure(&block, ch);
                    for (peak, magnitude) in maxima.iter_mut().zip(spectrum.magnitudes) {
                        *peak = peak.max(magnitude);
                    }
                }
            }
        }
        for (channel, maxima) in channels.iter_mut().zip(&peaks) {
            for (value, &peak) in channel.spectrogram[x * bins..(x + 1) * bins]
                .iter_mut()
                .zip(maxima)
            {
                *value = ((20. * peak.log10() + 96.) * (255. / 96.))
                    .round()
                    .clamp(0., 255.) as u8;
            }
        }
    }
    Ok((channels, columns, bins))
}

/// Analyze a PTS window around the selected packet, shifting it at track edges.
pub fn analyze_audio_context(
    session: &AnalysisSession,
    selected: FrameId,
    seconds: u32,
    cancelled: &AtomicBool,
) -> Result<AudioContext, AudioContextError> {
    check_cancelled(cancelled)?;
    let (stamps, bounds) = window(session, selected, seconds, cancelled)?;
    let Timeline {
        start_us,
        pcm,
        spans,
        skipped,
    } = decode_window(session, selected, &stamps, bounds, cancelled)?;
    let (channels, columns, bins) = analyze_channels(&pcm, &spans, cancelled)?;
    Ok(AudioContext {
        start_us,
        pcm,
        spans,
        channels,
        columns,
        bins,
        skipped,
    })
}

#[cfg(test)]
mod tests {
    use analyzer_core::demo::{DEMO_AAC_ADTS, build_demo_flv_bytes};
    use tokio_util::bytes::Bytes;
    use yams_diagnostics::DiagnosticReport;

    use super::*;
    use crate::AudioError;

    fn analyze(session: &AnalysisSession, frame: FrameId) -> AudioContext {
        analyze_audio_context(session, frame, 1, &AtomicBool::new(false)).unwrap()
    }

    #[test]
    fn edge_selections_use_the_full_duration_when_available() {
        let session =
            AnalysisSession::from_bytes("long.aac", DEMO_AAC_ADTS.repeat(8).into(), None).unwrap();
        let first = analyze(&session, FrameId(0));
        assert_eq!(first.start_us, 0);
        assert_eq!(first.samples(), 48_000);
        assert_eq!(first.frame_at(0), Some(FrameId(0)));
        let last = analyze(&session, FrameId(63));
        assert_eq!(last.samples(), 48_000);
        assert_eq!(last.span(FrameId(63)), Some(46_976..48_000));
        assert_eq!(last.frame_at(0), Some(FrameId(17)));
        assert_eq!(last.frame_sample(0), Some((FrameId(17), 128)));
        assert_eq!(last.frame_sample(895), Some((FrameId(17), 1023)));
        assert_eq!(last.frame_sample(896), Some((FrameId(18), 0)));
        assert_eq!(last.frame_sample(48_000), None);
        assert_eq!(last.frequency_hz(1), Some(46.875));
        assert_eq!(last.frequency_hz(513), None);
    }

    #[test]
    fn exact_sample_clock_and_clipped_window_are_bidirectional() {
        let session =
            AnalysisSession::from_bytes("long.aac", DEMO_AAC_ADTS.repeat(8).into(), None).unwrap();
        let center = FrameId(32);
        let context = analyze(&session, center);
        assert_eq!(
            context.start_us,
            session.frame_time(center).unwrap().micros() - 500_000
        );
        assert_eq!(context.samples(), 48_000);
        assert_eq!(context.span(FrameId(8)), Some(0..448));
        assert_eq!(context.span(center), Some(24_000..25_024));
        assert_eq!(context.span(FrameId(55)), Some(47_552..48_000));
        assert_eq!(context.frame_at(48_000), None);
        assert_eq!(context.skipped, 0);
        for span in &context.spans {
            assert_eq!(context.frame_at(span.samples.start), Some(span.frame_id));
            assert_eq!(context.frame_at(span.samples.end - 1), Some(span.frame_id));
        }
        assert_eq!(context.channels.len(), 2);
        for plane in &context.channels {
            assert_eq!(plane.waveform.len(), MAX_WAVEFORM_BINS);
            assert!(context.columns <= MAX_COLUMNS);
            assert_eq!(plane.spectrogram.len(), context.columns * context.bins);
        }
        for x in 0..context.columns {
            let span = interval(x, context.columns, context.samples());
            for sample in [span.start, span.end - 1] {
                let values = context.spectrum_at(sample, 1).unwrap();
                assert_eq!(
                    values.as_ptr(),
                    context.channels[1].spectrogram[x * context.bins..].as_ptr()
                );
            }
        }
        assert!(context.spectrum_at(context.samples(), 0).is_none());
        assert!(context.spectrum_at(0, 2).is_none());
    }

    #[test]
    fn flv_keeps_pts_gaps_but_not_clock_rounding_or_other_epochs() {
        let mut session =
            AnalysisSession::from_bytes("demo.flv", build_demo_flv_bytes(), None).unwrap();
        let ids: Vec<_> = session
            .frames
            .iter()
            .filter(|f| f.kind == FrameKind::Audio)
            .map(|f| f.id)
            .collect();
        let context = analyze(&session, ids[0]);
        assert_eq!(context.start_us, 0);
        assert_eq!(context.samples(), 235 * 48 + 1024);
        assert_eq!(context.span(ids[1]), Some(1824..2848));
        assert_eq!(context.frame_at(1024), None);
        assert_eq!(context.skipped, 0);
        assert_eq!(context.spans.len(), 5);
        for (&id, pts) in ids.iter().zip([100, 121, 143, 0, 21]) {
            session.frames[id.0 as usize].pts_ms = pts;
        }
        let before = analyze(&session, ids[1]);
        assert_eq!(before.start_us, 100_000);
        assert_eq!(before.span(ids[2]), Some(2048..3072));
        assert_eq!(before.span(ids[3]), None);
        let after = analyze(&session, ids[3]);
        assert_eq!(after.spans.len(), 2);
        assert_eq!(after.span(ids[3]), Some(0..1024));
    }

    #[test]
    fn damaged_packet_is_not_silence_and_spectrum_does_not_cross_it() {
        let mut session =
            AnalysisSession::from_bytes("short.aac", Bytes::from_static(DEMO_AAC_ADTS), None)
                .unwrap();
        session.frames[2].is_corrupted = true;
        session.frames[7].is_corrupted = true;
        let context = analyze(&session, FrameId(2));
        assert_eq!(context.skipped, 2);
        assert_eq!(context.samples(), 8 * 1024);
        assert_eq!(context.span(FrameId(2)), None);
        assert_eq!(context.frame_at(2500), None);
        assert!(context.spectrum_at(2500, 0).is_none());
        assert_eq!(context.frame_at(3072), Some(FrameId(3)));
        assert_eq!(context.frame_at(context.samples() - 1), None);
        assert!(
            context.pcm.samples[2 * 2048..2 * 3072]
                .iter()
                .all(|&s| s == 0.)
        );
        for x in 0..context.columns {
            if x * context.samples() / context.columns >= 2048
                && (x + 1) * context.samples() / context.columns <= 3072
            {
                assert!(
                    context
                        .channels
                        .iter()
                        .flat_map(
                            |plane| &plane.spectrogram[x * context.bins..(x + 1) * context.bins]
                        )
                        .all(|&v| v == 0)
                );
            }
        }
    }

    #[test]
    fn failed_window_preserves_the_selected_packet_instead_of_the_last_failure() {
        let mut session =
            AnalysisSession::from_bytes("PRIVATE.aac", DEMO_AAC_ADTS.into(), None).unwrap();
        let selected = FrameId(2);
        for frame in &mut session.frames {
            if frame.id == selected {
                // A truncated ADTS header between damaged packets has a
                // different cause from either the first or the last failure.
                frame.byte_range.end = frame.byte_range.start + 1;
            } else {
                frame.is_corrupted = true;
            }
        }
        let error = analyze_audio_context(&session, selected, 1, &false.into()).unwrap_err();
        assert!(matches!(error, AudioContextError::Decode(_)));
        assert!(matches!(
            find_source::<DecodeError>(&error),
            Some(DecodeError::DecoderFailed(_))
        ));
        assert_eq!(
            find_source::<AudioError>(&error).unwrap().frame_id(),
            selected
        );
        assert!(find_source::<codec_aac::errors::AACCodecError>(&error).is_some());
        assert!(matches!(
            find_source::<wire_codec::WireCodecError>(&error),
            Some(wire_codec::WireCodecError::UnexpectedEof { .. })
        ));
        let report = DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "wire.unexpected_eof");
        assert_eq!(report.frames()[0].operation(), "audio.context.decode");
        assert!(report.frames()[0].location().file().ends_with("context.rs"));
        assert_eq!(report.frames()[1].operation(), "decode.audio");
        let text = report.to_string();
        for field in [
            "selected=2",
            "failed=2",
            "skipped=8",
            "start_us=0",
            "end_us=1000000",
        ] {
            assert!(text.contains(field), "{text}");
        }
        assert!(error.to_string().contains("Frame #2"));
        assert!(!format!("{error:?} {error} {report}").contains("PRIVATE"));
    }

    #[test]
    fn a_clipped_window_without_audible_samples_has_no_decoder_failure() {
        let session = AnalysisSession::from_bytes("tone.aac", DEMO_AAC_ADTS.into(), None).unwrap();
        let stamp = Stamp::new(&session, &session.frames[0]);
        // An access unit straddling the left edge can be entirely clipped.
        assert!(matches!(
            decode_window(
                &session,
                stamp.id,
                &[stamp],
                22_000..1_022_000,
                &false.into()
            ),
            Err(AudioContextError::NoSamples(FrameId(0)))
        ));
    }

    #[test]
    fn opus_skips_config_and_keeps_the_original_packet_boundaries() {
        let data = Bytes::from_static(include_bytes!("test_opus.flv"));
        let session = AnalysisSession::from_bytes("opus.flv", data, None).unwrap();
        let context = analyze(&session, FrameId(8));
        assert_eq!(context.pcm.channels, 2);
        assert_eq!(context.samples(), 8 * 960);
        assert_eq!(context.span(FrameId(0)), None);
        assert_eq!(context.span(FrameId(8)), Some(6720..7680));
        assert_eq!(context.skipped, 0);
    }

    #[test]
    fn stft_uses_both_packets_and_does_not_cancel_opposite_phase_channels() {
        let flag = AtomicBool::new(false);
        let pcm = DecodedAudioChunk {
            sample_rate: 48_000,
            channels: 2,
            samples: (0..2048)
                .flat_map(|i| {
                    let v = 0.5 * (std::f32::consts::TAU * i as f32 / 64.).sin();
                    [v, -v]
                })
                .collect(),
        };
        let spans = [
            AudioSpan {
                frame_id: FrameId(1),
                first_sample: 0,
                samples: 0..1024,
            },
            AudioSpan {
                frame_id: FrameId(2),
                first_sample: 0,
                samples: 1024..2048,
            },
        ];
        let (planes, columns, bins) = analyze_channels(&pcm, &spans, &flag).unwrap();
        assert!(matches!(
            analyze_channels(&pcm, &spans, &true.into()),
            Err(AudioContextError::Cancelled)
        ));
        assert_eq!(planes[0].waveform[16], (0.5, 0.5));
        assert_eq!(planes[1].waveform[16], (-0.5, -0.5));
        for channel in planes {
            let seam = &channel.spectrogram[(columns / 2) * bins..(columns / 2 + 1) * bins];
            // A full window at the boundary retains the -6.02 dBFS, 750 Hz tone.
            assert_eq!(seam[16], 239);
            assert!(seam[0] < 16);
        }
    }

    #[test]
    fn invalid_and_cancelled_requests_do_not_publish_context() {
        let mut session =
            AnalysisSession::from_bytes("demo.flv", build_demo_flv_bytes(), None).unwrap();
        let first = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::Audio)
            .unwrap()
            .id;
        assert!(matches!(
            analyze_audio_context(&session, first, 1, &true.into()),
            Err(AudioContextError::Cancelled)
        ));
        assert!(matches!(
            analyze_audio_context(&session, first, u32::MAX, &false.into()),
            Err(AudioContextError::InvalidDuration(u32::MAX))
        ));
        assert!(matches!(
            analyze_audio_context(&session, FrameId(0), 1, &false.into()),
            Err(AudioContextError::NotAudio(FrameId(0)))
        ));
        assert!(matches!(
            analyze_audio_context(&session, FrameId(u32::MAX), 1, &false.into()),
            Err(AudioContextError::MissingFrame(FrameId(u32::MAX)))
        ));
        session.frames[first.0 as usize].codec = CodecKind::Unknown("PRIVATE_CODEC".into());
        let error = analyze_audio_context(&session, first, 1, &false.into()).unwrap_err();
        assert!(matches!(error, AudioContextError::UnsupportedCodec(id) if id == first));
        let report = DiagnosticReport::capture(&error).with_fallback(error.diagnostic().unwrap());
        assert_eq!(report.code(), "audio.unsupported");
        assert!(!format!("{error} {error:?} {report}").contains("PRIVATE_CODEC"));
    }
}
