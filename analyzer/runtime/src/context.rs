//! A bounded PCM timeline and its multiframe waveform and spectrogram.
mod playout;
pub use playout::{PlayoutPlan, PlayoutRegion, PreparedPlayout, analyze_audio_preview};

use analyzer_playback::AudioCursor;
use analyzer_playback::{AudioChannelPlot, AudioContext, AudioSpan, frame::measured_ranges};
use playout::{Replay, Slot};
use std::{
    ops::Range,
    sync::atomic::{AtomicBool, Ordering},
};

use analyzer_core::{AnalysisSession, FrameId, FrameKind, MediaFrame, TrackId};
use yams_diagnostics::{
    ContextError, Diagnostic, Reason, ResultExt, find_source, frame, reason, with_context,
};

use analyzer_playback::{AudioDecoder, DecodeError, DecodedAudioChunk, spectrum::SpectrumAnalyzer};

const MICROS_PER_SECOND: u32 = 1_000_000;
const FFT_SIZE: usize = 1024;
const MAX_COLUMNS: usize = 2048;
const MAX_WAVEFORM_BINS: usize = 8192;
// Preserve the existing maximum cost of 30 s at 96 kHz with eight planes.
// Higher rates and wider layouts share the same aggregate PCM and display budgets.
const FULL_RESOLUTION_PLANES: usize = 8;
pub(crate) const MAX_PCM_VALUES: usize = 30 * 96_000 * FULL_RESOLUTION_PLANES;
pub(crate) const MAX_CHANNELS: usize = u8::MAX as usize;

fn plane_limit(per_channel: usize, channels: usize) -> usize {
    per_channel.min(per_channel * FULL_RESOLUTION_PLANES / channels)
}

fn pcm_len(frame: FrameId, samples: usize, channels: usize) -> Result<usize, AudioContextError> {
    samples
        .checked_mul(channels)
        .filter(|&len| len <= MAX_PCM_VALUES)
        .ok_or(AudioContextError::WindowTooLarge {
            frame,
            samples,
            channels,
        })
}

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
    #[error("Select a nonempty audio interval of at most 30 seconds")]
    InvalidInterval,
    #[error("Requested interval is not covered by continuous measured PCM")]
    IncompleteInterval { frame: FrameId },
    #[error("Audio frame #{} is missing from track #{}", .frame.0, .track.0)]
    MissingTrackEntry { frame: FrameId, track: TrackId },
    #[error("Unsupported PCM layout at frame #{} ({sample_rate} Hz, {channels} channels)", .frame.0)]
    UnsupportedPcm {
        frame: FrameId,
        sample_rate: u32,
        channels: usize,
    },
    #[error("Audio window at frame #{} exceeds the PCM budget ({samples} samples × {channels} channels). Choose a shorter window.", .frame.0)]
    WindowTooLarge {
        frame: FrameId,
        samples: usize,
        channels: usize,
    },
    #[error("Too many missing audio signals around frame #{} for a listening preview", .0.0)]
    PlayoutLimit(FrameId),
    #[context]
    #[error("Could not replay the measured audio window · {}", decode_detail(.0))]
    PlayoutDecode,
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
            Self::InvalidInterval => reason!("audio.context.invalid_interval"),
            Self::IncompleteInterval { frame } => {
                reason!("audio.context.incomplete_interval", frame_id = frame.0)
            }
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
            Self::WindowTooLarge {
                frame,
                samples,
                channels,
            } => reason!(
                "audio.context.window_too_large",
                frame_id = frame.0,
                samples = *samples,
                channels = *channels
            ),
            Self::PlayoutDecode(error) => error.diagnostic_or("audio.playout.decode"),
            Self::PlayoutLimit(id) => reason!("audio.playout.limit", frame_id = id.0),
            Self::NoSamples(id) => reason!("audio.context.no_samples", selected = id.0),
            Self::Decode(error) => error.diagnostic_or("audio.context.decode"),
        })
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
    pts_ns: i128,
    resolution_us: u64,
}

// Keep the signed absolute clock until the requested boundary. At 384 kHz
// truncating PTS and the final block duration separately can lose a sample.
fn nearest(value: i128, scale: i128) -> i64 {
    let rounded = (value + value.signum() * (scale / 2)) / scale;
    rounded.clamp(i64::MIN.into(), i64::MAX.into()) as i64
}

impl Stamp {
    fn new(session: &AnalysisSession, frame: &MediaFrame) -> Self {
        let pts_ns = session.frame_time(frame.id).map_or_else(
            || i128::from(frame.pts_ms) * 1_000_000,
            |t| {
                t.checked_nanos()
                    .unwrap_or_else(|| i128::from(t.micros()) * 1000)
            },
        );
        Self {
            id: frame.id,
            pts_ns: pts_ns.clamp(i128::from(i64::MIN) * 1000, i128::from(i64::MAX) * 1000),
            resolution_us: session.timestamp_resolution_us(frame.id).unwrap_or(1000),
        }
    }

    fn us(self) -> i64 {
        (self.pts_ns / 1000) as i64
    }

    // An implicit AAC extension can double the core rate. Ask the container
    // for time, not for sample indices rounded to the configured core rate.
    fn presentation(self, session: &AnalysisSession) -> Option<Range<usize>> {
        let container = session.queries().container()?;
        // Only the container knows whether an empty PCM interval is an
        // authored trim or a packet whose decoded extent is unavailable.
        container
            .missing_audio_samples(self.id, MICROS_PER_SECOND)
            .or_else(|| container.audible_samples(self.id, MICROS_PER_SECOND))
    }

    fn audible_start(self, session: &AnalysisSession) -> Option<i64> {
        match self.presentation(session) {
            Some(range) if range.is_empty() => None,
            Some(range) => Some(self.sample_time(range.start, MICROS_PER_SECOND)),
            None => Some(self.us()),
        }
    }

    fn gap_end(self, session: &AnalysisSession) -> Option<i64> {
        if let Some(range) = self.presentation(session)
            && range.end != usize::MAX
        {
            return Some(self.sample_time(range.end, MICROS_PER_SECOND));
        }
        session
            .audio_duration_us(self.id)
            .filter(|&us| us > 0)
            .map(|us| self.us().saturating_add_unsigned(us))
    }

    fn sample_time(self, sample: usize, rate: u32) -> i64 {
        if sample == 0 {
            return self.us();
        }
        let rate = i128::from(rate);
        nearest(
            self.pts_ns * rate + sample as i128 * 1_000_000_000,
            rate * 1000,
        )
    }

    fn sample_offset(self, origin: i64, rate: u32) -> i64 {
        let nanos = self.pts_ns - i128::from(origin) * 1000;
        nearest(nanos * i128::from(rate), 1_000_000_000)
    }

    // A neighbouring timestamp may be quantized by one source tick.
    // Never bridge a longer clock hole or extrapolate packet duration.
    fn offset(self, origin: i64, rate: u32, written: usize, prior_length: usize) -> i64 {
        let offset = self.sample_offset(origin, rate);
        let packet_us = (prior_length as u64 * 1_000_000) / u64::from(rate);
        let tolerance = analyzer_playback::audio_clock_tolerance_us(self.resolution_us, packet_us);
        if written > 0 && offset.abs_diff(written as i64) <= u64::from(rate) * tolerance / 1_000_000
        {
            written as i64
        } else {
            offset
        }
    }
}

enum Window {
    Centered(u32),
    Interval(Range<i64>),
}

fn audible_edge(
    session: &AnalysisSession,
    stamps: impl Iterator<Item = Stamp>,
    cancelled: &AtomicBool,
) -> Result<Option<(Stamp, i64)>, AudioContextError> {
    for stamp in stamps {
        check_cancelled(cancelled)?;
        if let Some(start) = stamp.audible_start(session) {
            return Ok(Some((stamp, start)));
        }
    }
    Ok(None)
}

// A millisecond duration cannot distinguish a short or trimmed final
// access unit. Probe only the last playable packet, on a fresh decoder.
// The sequential pass still owns any failure, its cause and the skip count.
fn last_sample_time(
    cursor: &AudioCursor,
    session: &AnalysisSession,
    last: Stamp,
    cancelled: &AtomicBool,
) -> Result<Option<i64>, AudioContextError> {
    check_cancelled(cancelled)?;
    let chunk = match cursor.fresh().decode_request(
        session,
        last.id,
        analyzer_playback::AudioPurpose::Pcm,
        &mut || cancelled.load(Ordering::Relaxed),
    ) {
        Ok(chunk) if chunk.sample_rate > 0 && !chunk.layout.is_empty() => chunk,
        Err(DecodeError::Cancelled) => return Err(AudioContextError::Cancelled),
        _ => return Ok(None),
    };
    let samples = chunk.samples.len() / chunk.layout.len();
    let end = session
        .queries()
        .container()
        .and_then(|projection| projection.audible_samples(last.id, chunk.sample_rate))
        .map_or(samples, |r| r.end.min(samples));
    Ok(Some(last.sample_time(end, chunk.sample_rate)))
}

// Frame IDs, unlike PTS, are monotonic on a track. Stay on the selected side
// of clock resets rather than sorting unrelated epochs into the same window.
fn window(
    cursor: &AudioCursor,
    session: &AnalysisSession,
    selected: FrameId,
    selection: Window,
    cancelled: &AtomicBool,
) -> Result<(Vec<Stamp>, Range<i64>), AudioContextError> {
    let frame = session
        .frame(selected)
        .ok_or(AudioContextError::MissingFrame(selected))?;
    if frame.kind != FrameKind::Audio {
        return Err(AudioContextError::NotAudio(selected));
    }
    if frame
        .codec
        .id()
        .and_then(|id| cursor.provider(id))
        .is_none()
    {
        return Err(AudioContextError::UnsupportedCodec(selected));
    }
    let center = Stamp::new(session, frame);
    let binding = session.sample_binding(frame);
    let (width, mut earliest) = match &selection {
        Window::Centered(seconds) if matches!(seconds, 1 | 5 | 10 | 30) => {
            let width = i64::from(*seconds) * 1_000_000;
            // A selected padding packet can be arbitrarily far past the
            // last playable packet. Start the lookback at real media.
            (
                width,
                center
                    .audible_start(session)
                    .map(|t| t.saturating_sub(width)),
            )
        }
        Window::Centered(seconds) => return Err(AudioContextError::InvalidDuration(*seconds)),
        Window::Interval(range) => {
            let width = range
                .end
                .checked_sub(range.start)
                .filter(|n| (1..=30_000_000).contains(n))
                .ok_or(AudioContextError::InvalidInterval)?;
            // Keep the bounded search around the selected packet. A long
            // access unit (e.g. FLAC) may itself cover the requested start.
            // Only the decoded samples can prove coverage of the interval.
            let before = center.us() < range.start.saturating_sub(1_000_000);
            if center.us() >= range.end
                || (before
                    && !session
                        .audio_duration_us(selected)
                        .is_some_and(|duration| center.us().abs_diff(range.start) < duration))
            {
                return Err(AudioContextError::IncompleteInterval { frame: selected });
            }
            (width, Some(range.start))
        }
    };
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
        if f.codec != frame.codec
            || session.sample_binding(f) != binding
            || stamp.pts_ns >= stamps.last().unwrap().pts_ns
        {
            break;
        }
        // Take at most one packet straddling the left edge. A valid
        // packet can span more than a second at low sample rates.
        if let Some(edge) = earliest {
            let duration = session.audio_duration_us(id).unwrap_or(250_000);
            if stamp.us() < edge && stamp.us().abs_diff(edge) > duration {
                break;
            }
        } else if let Some(t) = stamp.audible_start(session) {
            earliest = Some(t.saturating_sub(width));
        }
        stamps.push(stamp);
        if earliest.is_some_and(|edge| stamp.us() <= edge) {
            break;
        }
    }
    stamps.reverse();
    // A fully trimmed packet warms the decoder, but does not locate either
    // edge. A damaged packet still owns time even when its PCM is unavailable.
    let centered = matches!(selection, Window::Centered(_));
    let mut left_edge = None;
    let mut start = match &selection {
        Window::Centered(_) => {
            left_edge = audible_edge(session, stamps.iter().copied(), cancelled)?.map(|(_, t)| t);
            let anchor = center.audible_start(session).unwrap_or(center.us());
            anchor
                .saturating_sub(width / 2)
                .max(left_edge.unwrap_or(center.us()))
        }
        Window::Interval(range) => range.start,
    };
    let mut limit = start.saturating_add(width);
    let mut reached_limit = false;
    let mut previous = center;
    for &id in ids.range(at + 1..).take(MAX_TRACK_ENTRIES) {
        check_cancelled(cancelled)?;
        let Some(f) = session.frame(id).filter(|f| f.kind == FrameKind::Audio) else {
            continue;
        };
        let stamp = Stamp::new(session, f);
        if f.codec != frame.codec
            || session.sample_binding(f) != binding
            || stamp.pts_ns <= previous.pts_ns
        {
            break;
        }
        previous = stamp;
        if centered && (left_edge.is_none() || stamp.us() >= limit) {
            match stamp.audible_start(session) {
                None if stamp.us() >= limit => continue,
                Some(first) if left_edge.is_none() => {
                    // All earlier packets, including the selection, were priming.
                    left_edge = Some(first);
                    start = first;
                    limit = start.saturating_add(width);
                }
                _ => {}
            }
        }
        if stamp.us() >= limit {
            reached_limit = true;
            break;
        }
        stamps.push(stamp);
    }
    if !reached_limit
        && let Some(left) = left_edge
        && start > left
        && let Some((last, anchor)) =
            audible_edge(session, stamps.iter().rev().copied(), cancelled)?
    {
        start = match last_sample_time(cursor, session, last, cancelled)? {
            Some(end) => end.min(limit).saturating_sub(width),
            None => {
                // A selection in padding must not jump past a damaged
                // predecessor. Keep the same context as selecting that
                // packet, borrowing further only up to its known extent.
                let at = start.min(anchor.saturating_sub(width / 2));
                last.gap_end(session)
                    .map_or(at, |end| at.min(end.saturating_sub(width)))
            }
        }
        .max(left);
    }
    // Preserve a packet straddling the left edge for sample-accurate trimming.
    let skip = stamps
        .partition_point(|s| s.us() <= start)
        .saturating_sub(1);
    stamps.drain(..skip);
    Ok((stamps, start..start.saturating_add(width)))
}

// Convert absolute PTS differences, not rounded frame durations, to avoid
// accumulated clock drift even when 1024 samples do not fill whole milliseconds.
fn sample_offset(us: i64, start_us: i64, rate: u32) -> i64 {
    let ticks = (i128::from(us) - i128::from(start_us)) * i128::from(rate);
    nearest(ticks, 1_000_000)
}

struct Timeline {
    start_us: i64,
    pcm: DecodedAudioChunk,
    spans: Vec<AudioSpan>,
    skipped: usize,
}

fn decode_window(
    cursor: AudioCursor,
    session: &AnalysisSession,
    selected: FrameId,
    stamps: &[Stamp],
    bounds: Range<i64>,
    cancelled: &AtomicBool,
    mut replay: Option<&mut Replay>,
) -> Result<Timeline, AudioContextError> {
    let mut decoder = cursor;
    let mut start_us = stamps[0].us().max(bounds.start);
    let mut spans: Vec<AudioSpan> = Vec::new();
    let mut pcm = DecodedAudioChunk {
        gaps: Vec::new(),
        sample_rate: 0,
        layout: analyzer_playback::ChannelLayout::discrete(0),
        probe: None,
        samples: Vec::new(),
    };
    let mut skipped = 0;
    // The last gap determines display extent, independently of which error
    // best explains a failed selection. Retain at most one decoder cause.
    let mut last_gap = None;
    let mut failure = None;
    let mut last_length = 0;
    let decode_failure = |failed: FrameId, error: DecodeError, skipped: usize| {
        Err(error).ctx(AudioContextError::Decode, |e| {
            frame!(
                "audio.context.decode",
                selected = selected.0,
                failed = failed.0,
                skipped,
                start_us = bounds.start,
                end_us = bounds.end
            )
            .with_reason(e.diagnostic())
        })
    };
    for &stamp in stamps {
        check_cancelled(cancelled)?;
        let chunk = match decoder.decode_request(
            session,
            stamp.id,
            analyzer_playback::AudioPurpose::Pcm,
            &mut || cancelled.load(Ordering::Relaxed),
        ) {
            Ok(chunk) => chunk,
            Err(DecodeError::Cancelled) => return Err(AudioContextError::Cancelled),
            Err(err @ DecodeError::UnsupportedTrack(_))
                if stamp.id == selected && decoder.program().is_some() =>
            {
                // Other packets may carry the requested programme. Their
                // PCM cannot stand in for an unavailable explicit selection.
                return decode_failure(stamp.id, err, skipped + 1);
            }
            Err(err) => {
                if let Some(log) = &mut replay {
                    log.record(stamp, Slot::Skipped);
                }
                if stamp.audible_start(session).is_some() {
                    last_gap = Some(stamp);
                }
                if failure.is_none() || stamp.id == selected {
                    failure = Some((stamp.id, err));
                }
                skipped += 1;
                continue;
            }
        };
        if !analyzer_core::model::AUDIO_PREVIEW_RATES_HZ.contains(&chunk.sample_rate)
            || !(1..=MAX_CHANNELS).contains(&chunk.layout.len())
            || chunk.samples.is_empty()
            || !chunk.valid_gaps()
            || !chunk.samples.len().is_multiple_of(chunk.layout.len())
        {
            return Err(AudioContextError::UnsupportedPcm {
                frame: stamp.id,
                sample_rate: chunk.sample_rate,
                channels: chunk.layout.len(),
            });
        }
        // A context has a single native PCM layout. Keep just the format
        // epoch containing the selection, without resampling or upmixing.
        if pcm.sample_rate != chunk.sample_rate || pcm.layout != chunk.layout {
            if !pcm.layout.is_empty() {
                if stamp.id > selected {
                    break;
                }
                start_us = stamp.us().max(bounds.start);
                spans.clear();
                if let Some(log) = &mut replay {
                    log.clear();
                }
                pcm.samples.clear();
                skipped = 0;
                failure = None;
                last_gap = None;
            }
            pcm.sample_rate = chunk.sample_rate;
            pcm.layout = chunk.layout.clone();
        }
        let stride = pcm.layout.len();
        let rate = pcm.sample_rate;
        let length = chunk.samples.len() / stride;
        let audible = session
            .queries()
            .container()
            .and_then(|projection| projection.audible_samples(stamp.id, rate));
        let first_sample = audible.as_ref().map_or(0, |r| r.start.min(length));
        let end_sample = audible.as_ref().map_or(length, |r| r.end.min(length));
        if end_sample <= first_sample {
            // A priming packet has already warmed the decoder. It owns no playback span.
            if let Some(log) = &mut replay {
                log.record(stamp, Slot::Priming);
            }
            continue;
        }
        // A PTS requested in microseconds can already select the first
        // audible sample even if its exact clock rounds a microsecond later.
        if audible.is_some()
            && pcm.samples.is_empty()
            && last_gap.is_none()
            && stamp.sample_offset(start_us, rate) > -(first_sample as i64)
        {
            let first_us = stamp.sample_time(first_sample, rate);
            start_us = first_us.max(start_us).min(bounds.end);
        }
        let max_samples = sample_offset(bounds.end, start_us, rate).max(0) as usize;
        let written = pcm.samples.len() / stride;
        let offset = stamp.offset(
            start_us,
            rate,
            written,
            if last_gap.is_none() { last_length } else { 0 },
        );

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
        if let Some(log) = &mut replay {
            log.record(
                stamp,
                if start < end {
                    Slot::Placed {
                        offset,
                        samples: start..end,
                    }
                } else {
                    Slot::Priming
                },
            );
        }
        if start >= end {
            continue;
        }
        // Only an actual placement supersedes a pending tail gap. A
        // clipped packet contributes neither coverage nor a new duration.
        last_gap = None;
        last_length = length;
        let first = (start as i64 - offset) as usize;
        pcm.samples.resize(pcm_len(stamp.id, end, stride)?, 0.);
        for run in measured_ranges(&chunk.gaps, first..first + (end - start)) {
            let at = start + (run.start - first);
            let samples = at..at + run.len();
            pcm.samples[samples.start * stride..samples.end * stride]
                .copy_from_slice(&chunk.samples[run.start * stride..run.end * stride]);
            spans.push(AudioSpan {
                frame_id: stamp.id,
                first_sample: run.start,
                samples,
            });
        }
    }
    if spans.is_empty() {
        let Some((failed, error)) = failure else {
            return Err(AudioContextError::NoSamples(selected));
        };
        return decode_failure(failed, error, skipped);
    }
    // Keep an undecodable tail visible, including a damaged selection at EOF.
    // When its duration is unknown, use the preceding block length only for
    // the display extent. No span is created for the missing PCM.
    if let Some(last) = last_gap {
        let boundary = last
            .gap_end(session)
            .map_or(bounds.end, |end| end.min(bounds.end));
        let mut end = sample_offset(boundary, start_us, pcm.sample_rate);
        if session.audio_duration_us(last.id).is_none_or(|us| us == 0) {
            // An edit can bound an estimate, but it does not establish
            // that one packet spans the rest of the movie.
            let estimate = last
                .sample_offset(start_us, pcm.sample_rate)
                .saturating_add(last_length as i64);
            end = end.min(estimate);
        }
        let len = pcm_len(last.id, end.max(0) as usize, pcm.layout.len())?;
        pcm.samples.resize(len.max(pcm.samples.len()), 0.);
    }
    // Rebuild after overlap resolution, so clipped samples cannot leave
    // stale holes. Timing gaps and gaps within a packet behave identically.
    let mut cursor = 0;
    for span in &spans {
        if cursor < span.samples.start {
            pcm.gaps.push(cursor..span.samples.start);
        }
        cursor = span.samples.end;
    }
    let frames = pcm.samples.len() / pcm.layout.len();
    if cursor < frames {
        pcm.gaps.push(cursor..frames);
    }
    Ok(Timeline {
        start_us,
        pcm,
        spans,
        skipped,
    })
}

/// Sample coordinates of a waveform bin or spectrogram column. A bin
/// outside the plot has an empty extent after the last sample.
pub fn bin_samples(index: usize, count: usize, samples: usize) -> Range<usize> {
    if index >= count {
        return samples..samples;
    }
    let edge = |i: usize| (i as u128 * samples as u128 / count as u128) as usize;
    edge(index)..edge(index + 1)
}

fn envelope(
    pcm: &DecodedAudioChunk,
    channel: usize,
    cancelled: &AtomicBool,
) -> Result<Vec<Option<(f32, f32)>>, AudioContextError> {
    let stride = pcm.layout.len();
    let samples = pcm.samples.len() / stride;
    let bins = samples.min(plane_limit(MAX_WAVEFORM_BINS, stride));
    let mut output = Vec::with_capacity(bins);
    for i in 0..bins {
        check_cancelled(cancelled)?;
        let range = bin_samples(i, bins, samples);
        let values = measured_ranges(&pcm.gaps, range)
            .flat_map(|run| pcm.samples[run.start * stride..run.end * stride].chunks_exact(stride))
            .map(|s| (s[channel], s[channel]));
        output.push(values.reduce(|(lo, hi), (a, b)| (lo.min(a), hi.max(b))));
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
    let stride = pcm.layout.len();
    let samples = pcm.samples.len() / stride;
    let columns = samples.div_ceil(64).min(plane_limit(MAX_COLUMNS, stride));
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
        gaps: Vec::new(),
        sample_rate: pcm.sample_rate,
        layout: pcm.layout.clone(),
        probe: None,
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
        let column = bin_samples(x, columns, samples);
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
                    check_cancelled(cancelled)?;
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

/// Decode a fixed half-open PTS interval at the native sample rate. Select
/// the packet at or immediately before its start, in the intended clock
/// epoch. Use the same nearest-sample rounding as context playback. Unlike
/// the centered display window, this never shifts the clip or pads a gap.
pub fn decode_audio_interval(
    cursor: AudioCursor,
    session: &AnalysisSession,
    selected: FrameId,
    interval_us: Range<i64>,
    cancelled: &AtomicBool,
) -> Result<DecodedAudioChunk, AudioContextError> {
    check_cancelled(cancelled)?;
    let (stamps, bounds) = window(
        &cursor,
        session,
        selected,
        Window::Interval(interval_us),
        cancelled,
    )?;
    let timeline = decode_window(
        cursor,
        session,
        selected,
        &stamps,
        bounds.clone(),
        cancelled,
        None,
    )?;
    let pcm = timeline.pcm;
    let expected = sample_offset(bounds.end, bounds.start, pcm.sample_rate);
    if timeline.start_us != bounds.start
        || expected <= 0
        || expected as usize != pcm.samples.len() / pcm.layout.len()
        || !pcm.gaps.is_empty()
    {
        return Err(AudioContextError::IncompleteInterval { frame: selected });
    }
    Ok(pcm)
}

/// Analyze a PTS window around the selected packet, shifting it at track edges.
pub fn analyze_audio_context(
    cursor: AudioCursor,
    session: &AnalysisSession,
    selected: FrameId,
    seconds: u32,
    cancelled: &AtomicBool,
) -> Result<AudioContext, AudioContextError> {
    measured_window(cursor, session, selected, seconds, cancelled, None)
}

fn measured_window(
    cursor: AudioCursor,
    session: &AnalysisSession,
    selected: FrameId,
    seconds: u32,
    cancelled: &AtomicBool,
    replay: Option<&mut Replay>,
) -> Result<AudioContext, AudioContextError> {
    check_cancelled(cancelled)?;
    let (stamps, bounds) = window(
        &cursor,
        session,
        selected,
        Window::Centered(seconds),
        cancelled,
    )?;
    let Timeline {
        start_us,
        pcm,
        spans,
        skipped,
    } = decode_window(
        cursor, session, selected, &stamps, bounds, cancelled, replay,
    )?;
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
    use analyzer_core::CodecKind;
    use analyzer_inputs::demo::{DEMO_AAC_ADTS, build_demo_flv_bytes};
    use tokio_util::bytes::Bytes;
    use yams_diagnostics::DiagnosticReport;

    use super::*;
    use analyzer_playback::FrameError;

    fn analyze(session: &AnalysisSession, frame: FrameId) -> AudioContext {
        analyze_audio_context(
            analyzer_decode::playback().audio(),
            session,
            frame,
            1,
            &AtomicBool::new(false),
        )
        .unwrap()
    }

    #[test]
    fn an_edit_is_aligned_by_its_first_sample_instead_of_a_rounded_microsecond() {
        let input = Bytes::from_static(include_bytes!("../../decode/tests/aac-eld-512.mp4"));
        let session = analyzer_inputs::Inputs::from_bytes("edit.mp4", input, None).unwrap();
        let frame = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::Audio)
            .unwrap()
            .id;
        let read = |start| {
            decode_audio_interval(
                analyzer_decode::playback().audio(),
                &session,
                frame,
                start..start + 1000,
                &false.into(),
            )
        };
        // 289 / 48000 seconds equals 6020.833... us. Either adjacent
        // integer timestamp selects the same first sample.
        let first = read(6020).unwrap();
        assert_eq!(first.samples.len(), 48 * first.layout.len());
        assert_eq!(read(6021).unwrap().samples, first.samples);
        assert!(matches!(
            read(6000),
            Err(AudioContextError::IncompleteInterval { .. })
        ));
    }

    #[test]
    fn fixed_interval_preserves_native_samples_and_rejects_uncovered_edges() {
        let session =
            analyzer_inputs::Inputs::from_bytes("long.aac", DEMO_AAC_ADTS.repeat(8).into(), None)
                .unwrap();
        let read = |range| {
            decode_audio_interval(
                analyzer_decode::playback().audio(),
                &session,
                FrameId(0),
                range,
                &AtomicBool::new(false),
            )
        };
        let reference = analyze(&session, FrameId(0));
        let part = read(10_000..70_000).unwrap();
        let channels = part.layout.len();
        assert_eq!(part.sample_rate, 48_000);
        assert_eq!(
            part.samples,
            reference.pcm.samples[480 * channels..3360 * channels]
        );
        assert!(matches!(
            read(-10_000..30_000),
            Err(AudioContextError::IncompleteInterval { .. })
        ));
        assert!(matches!(
            read(0..2_000_000),
            Err(AudioContextError::IncompleteInterval { .. })
        ));
        assert!(matches!(
            read(0..30_000_001),
            Err(AudioContextError::InvalidInterval)
        ));
        assert!(matches!(
            read(i64::MIN..i64::MAX),
            Err(AudioContextError::InvalidInterval)
        ));
    }

    #[test]
    fn edge_selections_use_the_full_duration_when_available() {
        let session =
            analyzer_inputs::Inputs::from_bytes("long.aac", DEMO_AAC_ADTS.repeat(8).into(), None)
                .unwrap();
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
            analyzer_inputs::Inputs::from_bytes("long.aac", DEMO_AAC_ADTS.repeat(8).into(), None)
                .unwrap();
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
            let span = bin_samples(x, context.columns, context.samples());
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
            analyzer_inputs::Inputs::from_bytes("demo.flv", build_demo_flv_bytes(), None).unwrap();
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
    fn packet_rounded_outside_the_right_edge_cannot_clear_an_earlier_gap() {
        let mut session = analyzer_inputs::Inputs::from_bytes(
            "short.aac",
            Bytes::from_static(DEMO_AAC_ADTS),
            None,
        )
        .unwrap();
        session.frames[1].is_corrupted = true;
        let stamps = [0, 1, 2].map(|i| Stamp::new(&session, &session.frames[i]));
        // The third packet begins inside the window in PTS, but its
        // first sample rounds to the exclusive endpoint.
        let edge = stamps[2].us() + 1;
        let timeline = decode_window(
            analyzer_decode::playback().audio(),
            &session,
            stamps[1].id,
            &stamps,
            0..edge,
            &false.into(),
            None,
        )
        .unwrap();
        assert_eq!(timeline.skipped, 1);
        assert_eq!(
            timeline.pcm.gaps.as_slice(),
            std::slice::from_ref(&(1024..2048))
        );
        assert_eq!(timeline.spans.len(), 1);
    }

    #[test]
    fn damaged_packet_is_not_silence_and_spectrum_does_not_cross_it() {
        let mut session = analyzer_inputs::Inputs::from_bytes(
            "short.aac",
            Bytes::from_static(DEMO_AAC_ADTS),
            None,
        )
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
            analyzer_inputs::Inputs::from_bytes("PRIVATE.aac", DEMO_AAC_ADTS.into(), None).unwrap();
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
        let error = analyze_audio_context(
            analyzer_decode::playback().audio(),
            &session,
            selected,
            1,
            &false.into(),
        )
        .unwrap_err();
        assert!(matches!(error, AudioContextError::Decode(_)));
        assert!(matches!(
            find_source::<DecodeError>(&error),
            Some(DecodeError::DecoderFailed(_))
        ));
        assert_eq!(
            find_source::<FrameError>(&error).unwrap().frame_id(),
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
        let session =
            analyzer_inputs::Inputs::from_bytes("tone.aac", DEMO_AAC_ADTS.into(), None).unwrap();
        let stamp = Stamp::new(&session, &session.frames[0]);
        // An access unit straddling the left edge can be entirely clipped.
        assert!(matches!(
            decode_window(
                analyzer_decode::playback().audio(),
                &session,
                stamp.id,
                &[stamp],
                22_000..1_022_000,
                &false.into(),
                None
            ),
            Err(AudioContextError::NoSamples(FrameId(0)))
        ));
    }

    #[test]
    fn opus_skips_config_and_keeps_the_original_packet_boundaries() {
        let data = Bytes::from_static(include_bytes!("../../decode/src/test_opus.flv"));
        let session = analyzer_inputs::Inputs::from_bytes("opus.flv", data, None).unwrap();
        let context = analyze(&session, FrameId(8));
        assert_eq!(context.pcm.layout.len(), 2);
        assert_eq!(context.samples(), 8 * 960);
        assert_eq!(context.span(FrameId(0)), None);
        assert_eq!(context.span(FrameId(8)), Some(6720..7680));
        assert_eq!(context.skipped, 0);
    }

    #[test]
    fn zero_byte_frames_within_one_packet_have_no_samples_or_spectra() {
        // Reuse only the FLV header and OpusHead, then put an independently
        // framed VBR packet in a single Enhanced Audio tag at PTS zero.
        let open = |packet: &[u8]| {
            let mut data = include_bytes!("../../decode/src/test_opus.flv")[..52].to_vec();
            let size = packet.len() as u32 + 5;
            data.push(8);
            data.extend_from_slice(&size.to_be_bytes()[1..]);
            data.extend_from_slice(&[0; 7]);
            data.extend_from_slice(b"\x91Opus");
            data.extend_from_slice(packet);
            data.extend_from_slice(&(size + 11).to_be_bytes());
            analyzer_inputs::Inputs::from_bytes("partial.flv", data.into(), None).unwrap()
        };
        let id = FrameId(1);
        let mixed = open(&[0xfa, 0, 0xff, 0xfe]);
        let data = analyze(&mixed, id);
        assert_eq!(data.samples(), 1920);
        assert_eq!(data.skipped, 0);
        assert_eq!(data.pcm.gaps.as_slice(), std::slice::from_ref(&(0..960)));
        assert_eq!(data.span(id), Some(960..1920));
        assert_eq!(data.frame_sample(959), None);
        assert_eq!(data.frame_sample(960), Some((id, 960)));
        assert_eq!(data.channels[0].waveform[959], None);
        assert_eq!(data.channels[0].waveform[960], Some((0., 0.)));
        assert!(data.spectrum_at(959, 0).is_none());
        assert!(data.spectrum_at(960, 0).is_some());

        // Code 3: measured, missing, measured. Each run must retain the
        // original frame-relative offset, including after the inner gap.
        let split = open(&[0xfb, 0x83, 2, 0, 0xff, 0xfe, 0xff, 0xfe]);
        let mut data = analyze(&split, id);
        assert_eq!(data.frame_spans(id).len(), 2);
        assert_eq!(data.span(id), Some(0..2880));
        assert_eq!(data.frame_sample(1919), None);
        assert_eq!(data.frame_sample(1920), Some((id, 1920)));
        assert_eq!(data.context_sample(id, 1919), None);
        assert_eq!(data.context_sample(id, 1920), Some(1920));
        assert_eq!(data.context_sample(id, 2880), None);
        data.pcm.samples[..960 * 2].fill(1.);
        let levels = data.span_levels(id, 0).unwrap();
        assert_eq!(levels.rms, 0.5_f32.sqrt());
        assert_eq!(levels.peak, 1.);
        assert_eq!(data.span_levels(id, 2), None);
    }

    #[test]
    fn stft_uses_both_packets_and_does_not_cancel_opposite_phase_channels() {
        let flag = AtomicBool::new(false);
        let pcm = DecodedAudioChunk {
            gaps: Vec::new(),
            sample_rate: 48_000,
            layout: analyzer_playback::ChannelLayout::stereo(),
            probe: None,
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
        assert_eq!(planes[0].waveform[16], Some((0.5, 0.5)));
        assert_eq!(planes[1].waveform[16], Some((-0.5, -0.5)));
        for channel in planes {
            let seam = &channel.spectrogram[(columns / 2) * bins..(columns / 2 + 1) * bins];
            // A full window at the boundary retains the -6.02 dBFS, 750 Hz tone.
            assert_eq!(seam[16], 239);
            assert!(seam[0] < 16);
        }
    }

    #[test]
    fn wide_layouts_share_the_existing_context_budgets() {
        let id = FrameId(17);
        assert_eq!(pcm_len(id, 96_000 * 30, 8).unwrap(), MAX_PCM_VALUES);
        assert_eq!(pcm_len(id, 48_000, 255).unwrap(), 48_000 * 255);
        for samples in [MAX_PCM_VALUES / 255 + 1, usize::MAX] {
            assert!(matches!(
                pcm_len(id, samples, 255),
                Err(AudioContextError::WindowTooLarge { frame, channels: 255, .. }) if frame == id
            ));
        }
        for limit in [MAX_COLUMNS, MAX_WAVEFORM_BINS] {
            for channels in 1..=255 {
                let bins = plane_limit(limit, channels);
                assert!(bins > 0 && bins * channels <= limit * 8);
                if channels <= 8 {
                    assert_eq!(bins, limit);
                }
            }
        }
    }

    #[test]
    fn invalid_and_cancelled_requests_do_not_publish_context() {
        let mut session =
            analyzer_inputs::Inputs::from_bytes("demo.flv", build_demo_flv_bytes(), None).unwrap();
        let first = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::Audio)
            .unwrap()
            .id;
        assert!(matches!(
            analyze_audio_context(
                analyzer_decode::playback().audio(),
                &session,
                first,
                1,
                &true.into()
            ),
            Err(AudioContextError::Cancelled)
        ));
        assert!(matches!(
            analyze_audio_context(
                analyzer_decode::playback().audio(),
                &session,
                first,
                u32::MAX,
                &false.into()
            ),
            Err(AudioContextError::InvalidDuration(u32::MAX))
        ));
        assert!(matches!(
            analyze_audio_context(
                analyzer_decode::playback().audio(),
                &session,
                FrameId(0),
                1,
                &false.into()
            ),
            Err(AudioContextError::NotAudio(FrameId(0)))
        ));
        assert!(matches!(
            analyze_audio_context(
                analyzer_decode::playback().audio(),
                &session,
                FrameId(u32::MAX),
                1,
                &false.into()
            ),
            Err(AudioContextError::MissingFrame(FrameId(u32::MAX)))
        ));
        session.frames[first.0 as usize].codec = CodecKind::Unknown("PRIVATE_CODEC".into());
        let error = analyze_audio_context(
            analyzer_decode::playback().audio(),
            &session,
            first,
            1,
            &false.into(),
        )
        .unwrap_err();
        assert!(matches!(error, AudioContextError::UnsupportedCodec(id) if id == first));
        let report = DiagnosticReport::capture(&error).with_fallback(error.diagnostic().unwrap());
        assert_eq!(report.code(), "audio.unsupported");
        assert!(!format!("{error} {error:?} {report}").contains("PRIVATE_CODEC"));
    }
}
