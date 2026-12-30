use std::num::{NonZeroU32, NonZeroU64, NonZeroU128};

use codec_common::audio::{AudioCodecCommon, AudioConfig, AudioPresentation};
use media_core::sample::SampleClock;
use mp4_formats::{
    boxes::{EditBox, EditListBox, EditListEntry},
    header::FullBoxHeader,
};

use super::{VIDEO_TIMESCALE, VideoPresentation};
use crate::errors::{Mp4AdapterError, Mp4AdapterResult};

pub(super) fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

/// Project a rational source clock into nanoseconds. The track starts at
/// the first source timestamp, even if playback restarts on each loop.
/// Source records have u64 timestamps. A duration or repeat offset can
/// move the next boundary past u64::MAX while the media time still fits.
#[derive(Clone, Copy)]
pub struct VideoSourceClock {
    numerator: NonZeroU32,
    denominator: NonZeroU32,
    first: u64,
    origin_ns: u64,
    tick_stride: u64,
    ns_stride: u64,
}

impl VideoSourceClock {
    const NS_PER_SECOND: u32 = 1_000_000_000;

    pub fn new(
        numerator: NonZeroU32,
        denominator: NonZeroU32,
        first: u64,
        repeat: Option<NonZeroU128>,
    ) -> Mp4AdapterResult<Self> {
        let divisor = u64::from(denominator.get());
        // Reachable phases form one residue class in each output clock.
        // Reduce before multiplication so even a wide period is safe.
        let stride = |rate: u32| {
            repeat.map_or(divisor, |period| {
                let step = (period.get() % u128::from(divisor))
                    * u128::from(numerator.get())
                    * u128::from(rate);
                gcd(divisor, (step % u128::from(divisor)) as u64)
            })
        };
        Ok(Self {
            numerator,
            denominator,
            first,
            origin_ns: Self::nanos(u128::from(first), numerator, denominator)?,
            tick_stride: stride(VIDEO_TIMESCALE),
            ns_stride: stride(Self::NS_PER_SECOND),
        })
    }

    fn nanos(ticks: u128, n: NonZeroU32, d: NonZeroU32) -> Mp4AdapterResult<u64> {
        // An overflowing product cannot fit in u64 after division by u32.
        ticks
            .checked_mul(u128::from(n.get()) * u128::from(Self::NS_PER_SECOND))
            .and_then(|value| u64::try_from(value / u128::from(d.get())).ok())
            .ok_or_else(|| {
                Mp4AdapterError::InvalidSampleTable("video timestamp exceeds nanoseconds".into())
            })
    }

    fn endpoints(&self, start: u128, end: u128) -> Mp4AdapterResult<(u64, u64)> {
        if start < u128::from(self.first) || start >= end {
            return Err(Mp4AdapterError::InvalidSampleTable(
                "invalid video source interval".into(),
            ));
        }
        Ok((
            Self::nanos(start, self.numerator, self.denominator)?,
            Self::nanos(end, self.numerator, self.denominator)?,
        ))
    }

    /// Plain media delivery truncates absolute endpoints, with no MP4
    /// timescale or sample_delta constraint. Even the smallest reachable
    /// fractional start must advance by at least one nanosecond.
    pub fn nanosecond_interval(
        &self,
        start: u128,
        end: u128,
    ) -> Mp4AdapterResult<(u64, NonZeroU64)> {
        let (from, until) = self.endpoints(start, end)?;
        let rate = u128::from(self.numerator.get()) * u128::from(Self::NS_PER_SECOND);
        let phase = (start * rate) % u128::from(self.ns_stride);
        if phase + (end - start) * rate < u128::from(self.denominator.get()) {
            return Err(Mp4AdapterError::InvalidSampleTable(
                "video duration collapses to zero".into(),
            ));
        }
        Ok((
            from,
            NonZeroU64::new(until - from).expect("all phases advance"),
        ))
    }

    fn boundary(&self, ns: u64, rounded: u128) -> Mp4AdapterResult<u64> {
        let projected = rescale_ns_to_ticks(ns - self.origin_ns, VIDEO_TIMESCALE);
        // Subtracting two truncated endpoints can be on the opposite
        // side of a half tick. Move by at most one nanosecond, only at
        // that boundary, to encode the single rational rounding.
        match u128::from(projected).cmp(&rounded) {
            std::cmp::Ordering::Less => ns.checked_add(1),
            std::cmp::Ordering::Greater => ns.checked_sub(1),
            std::cmp::Ordering::Equal => Some(ns),
        }
        .ok_or_else(|| Mp4AdapterError::InvalidSampleTable("video clock overflow".into()))
    }

    /// Return the absolute DTS and duration. ISO/IEC 14496-12 §8.6.1.1
    /// requires a positive, representable sample_delta at every phase.
    pub fn interval(&self, start: u128, end: u128) -> Mp4AdapterResult<(u64, NonZeroU64)> {
        let invalid = || {
            Mp4AdapterError::InvalidSampleTable(
                "video interval cannot maintain positive u32 stts steps".into(),
            )
        };
        // Checking both nanosecond endpoints first also bounds all scaled
        // numerators below 2^96, including the original (unrounded) step.
        let (from, until) = self.endpoints(start, end)?;
        let rate = u128::from(self.numerator.get()) * u128::from(VIDEO_TIMESCALE);
        let divisor = u128::from(self.denominator.get());
        let base = (start - u128::from(self.first)) * rate + divisor / 2;
        let step = (end - start) * rate;
        let stride = u128::from(self.tick_stride);
        let min = base % stride;
        let max = min + divisor - stride;
        if min + step < divisor || (max + step) / divisor > u128::from(u32::MAX) {
            return Err(invalid());
        }
        if stride != divisor || u128::from(self.ns_stride) != divisor {
            // Each projected endpoint is strictly within 1 ns of its
            // relative time. A whole-ns endpoint is exact on every pass
            // when the period is also an integral number of nanoseconds.
            let rate = u128::from(self.numerator.get()) * u128::from(Self::NS_PER_SECOND);
            let integral =
                |point: u128| ((point - u128::from(self.first)) * rate).is_multiple_of(divisor);
            let exact_endpoint =
                u128::from(self.ns_stride) == divisor && (integral(start) || integral(end));
            let longest = ((end - start) * rate).div_ceil(divisor) + u128::from(!exact_endpoint);
            if longest > VideoDuration::MAX_NS {
                return Err(invalid());
            }
        }
        let start_ns = self.boundary(from, base / divisor)?;
        let end_ns = self.boundary(until, (base + step) / divisor)?;
        let duration = NonZeroU64::new(end_ns - start_ns).ok_or_else(invalid)?;
        VideoDuration::checked(start_ns, Some(duration))?;
        Ok((start_ns, duration))
    }
}

/// ISO/IEC 14496-12 §8.6.1.1. Round each timestamp from the same origin.
/// Every non-final stts step must be positive and fit sample_delta.
pub(super) fn video_decode_tick(
    origin_ns: u64,
    dts_ns: u64,
    previous: Option<u64>,
) -> Mp4AdapterResult<u64> {
    let relative = dts_ns.checked_sub(origin_ns).ok_or_else(|| {
        Mp4AdapterError::InvalidSampleTable("video DTS precedes the track origin".into())
    })?;
    let tick = rescale_ns_to_ticks(relative, VIDEO_TIMESCALE);
    if let Some(prev) = previous
        && tick
            .checked_sub(prev)
            .is_none_or(|step| step == 0 || step > u64::from(u32::MAX))
    {
        return Err(Mp4AdapterError::InvalidSampleTable(format!(
            "video DTS {tick} is not a positive stts step from {prev} at timescale {VIDEO_TIMESCALE}"
        )));
    }
    Ok(tick)
}

pub(super) fn video_composition_tick(origin_ns: u64, pts_ns: u64) -> i64 {
    rescale_signed_ns_to_ticks(i128::from(pts_ns) - i128::from(origin_ns), VIDEO_TIMESCALE)
}

/// The fragment origin can still move while waiting for the first audio
/// packet. Check the interval before accepting it and quantize both ends
/// against the same final origin as the sample's DTS.
#[derive(Debug, Clone, Copy)]
pub(super) struct VideoDuration(NonZeroU64);

impl VideoDuration {
    const MAX_NS: u128 = u32::MAX as u128 * 1_000_000_000 / VIDEO_TIMESCALE as u128;

    pub(super) fn checked(
        dts_ns: u64,
        duration: Option<NonZeroU64>,
    ) -> Mp4AdapterResult<Option<Self>> {
        let Some(duration) = duration else {
            return Ok(None);
        };
        if dts_ns.checked_add(duration.get()).is_none() || u128::from(duration.get()) > Self::MAX_NS
        {
            return Err(Mp4AdapterError::InvalidSampleTable(
                "video duration exceeds the decode clock or u32 ticks".into(),
            ));
        }
        Ok(Some(Self(duration)))
    }

    pub(super) fn ticks(self, origin_ns: u64, dts_ns: u64) -> u32 {
        let start = dts_ns.saturating_sub(origin_ns);
        let tick = |ns| rescale_ns_to_ticks(ns, VIDEO_TIMESCALE);
        let delta = tick(start + self.0.get()) - tick(start);
        u32::try_from(delta.max(1)).expect("checked video duration")
    }
}

/// First selected audio packet after adapting its sample description.
/// Priming signalled inside the codec is not a second movie edit.
pub struct RemuxAudioStart {
    pub timescale: NonZeroU32,
    pub dts_ns: u64,
    pub presentation: Option<AudioPresentation>,
}

pub(super) fn audio_sample_ticks(
    codec: AudioCodecCommon,
    scale: NonZeroU32,
    duration: Option<NonZeroU64>,
    packet: u32,
) -> u32 {
    // ETSI TS 102 366 F.2 requires a complete sample_delta. Presentation
    // trimming is independent of the coded audio duration.
    if codec == AudioCodecCommon::EAC3 {
        return packet;
    }
    let packet = packet.max(1);
    duration.map_or(packet, |duration| {
        rescale_ns_to_ticks(duration.get(), scale.get()).clamp(1, u64::from(packet)) as u32
    })
}

impl RemuxAudioStart {
    /// The movie writer derives all preceding durations from adjacent DTS.
    /// Only the final packet can shorten the selected decode extent. For
    /// non-Opus edits its intrinsic length comes from the active description.
    pub fn check_end(
        &self,
        last_dts_ns: u64,
        last_clock: SampleClock,
        last_config: &AudioConfig,
    ) -> Mp4AdapterResult<()> {
        let Some(edit) = self.presentation.filter(|edit| edit.skip_samples != 0) else {
            return Ok(());
        };
        let delta = last_dts_ns.checked_sub(self.dts_ns).ok_or_else(|| {
            Mp4AdapterError::InvalidSampleTable("audio decode clock moved backwards".into())
        })?;
        let start = rescale_ns_to_ticks(delta, self.timescale.get());
        let duration =
            crate::timeline::u_ticks_to_ns(last_clock.duration.into(), last_clock.timescale);
        let ticks = audio_sample_ticks(
            last_config.into(),
            self.timescale,
            NonZeroU64::new(duration),
            crate::track::audio_default_sample_ticks(last_config),
        );
        let end = start.checked_add(u64::from(ticks)).ok_or_else(|| {
            Mp4AdapterError::InvalidSampleTable(
                "audio decode duration exceeds the track clock".into(),
            )
        })?;
        if end <= edit.skip_samples {
            return Err(Mp4AdapterError::InvalidSampleTable(
                "recording ended in audio priming".into(),
            ));
        }
        Ok(())
    }
}

/// Convert the entire composition interval once, rounding its exclusive
/// end up so the last picture is never truncated by a clock conversion.
pub(super) fn video_media_span(source_ticks: i128, scale: NonZeroU32) -> Option<NonZeroU64> {
    let ticks = u128::try_from(source_ticks)
        .ok()?
        .checked_mul(u128::from(VIDEO_TIMESCALE))?
        .div_ceil(u128::from(scale.get()));
    NonZeroU64::new(u64::try_from(ticks).ok()?)
}

/// Constant-space preflight for a video cut requiring a presentation edit.
/// Track the source composition interval separately from the output stts/ctts
/// clocks. The final presented picture need not be the final decoded picture.
pub struct VideoClipTiming {
    first_dts_ns: u64,
    source_first: i128,
    latest: Option<(SampleClock, i128)>,
    first: i128,
    last: Option<(u64, SampleClock)>,
}

impl VideoClipTiming {
    pub fn new(first_dts_ns: u64) -> Self {
        Self {
            first_dts_ns,
            source_first: i128::MAX,
            latest: None,
            first: i128::MAX,
            last: None,
        }
    }

    pub fn push(&mut self, clock: SampleClock, dts_ns: u64, pts_ns: u64) -> Mp4AdapterResult<()> {
        let invalid = || {
            Mp4AdapterError::InvalidSampleTable(
                "video edit spans incompatible or unrepresentable sample clocks".into(),
            )
        };
        if clock.composition_offset == i64::from(i32::MIN) {
            // The non-output marker is a sentinel, not a negative CTS.
            return Err(invalid());
        }
        let dts = video_decode_tick(self.first_dts_ns, dts_ns, self.last.map(|p| p.0))?;
        let pts = i128::from(video_composition_tick(self.first_dts_ns, pts_ns));
        if let Some((_, prior)) = self.last
            && clock.timescale != prior.timescale
        {
            return Err(invalid());
        }
        self.first = self.first.min(pts);
        self.source_first = self.source_first.min(clock.pts());
        if self
            .latest
            .is_none_or(|(prior, _)| clock.pts() > prior.pts())
        {
            self.latest = Some((clock, pts));
        }
        self.last = Some((dts, clock));
        Ok(())
    }

    pub fn finish(
        self,
        edit: &crate::timeline::VideoEdit,
        audio: Option<RemuxAudioStart>,
    ) -> Mp4AdapterResult<VideoPresentation> {
        let unknown = || {
            Mp4AdapterError::InvalidSampleTable(
                "video edit requires a known final sample duration".into(),
            )
        };
        let (latest, pts) = self.latest.ok_or_else(unknown)?;
        let end = edit.composition_end(latest).ok_or_else(unknown)?;
        // The next CTS can lie outside this cut. Keep the full picture in
        // mdhd and apply clipping in elst.
        let media_span =
            video_media_span(end - self.source_first, latest.timescale).ok_or_else(unknown)?;
        let delta = self.first + i128::from(media_span.get()) - pts;
        if delta <= 0
            || (self.last.is_some_and(|(_, c)| c.pts() == latest.pts())
                && delta > i128::from(u32::MAX))
        {
            return Err(unknown());
        }
        let (skip, span) = edit
            .clip_ns(self.source_first, end)
            .map_err(|e| Mp4AdapterError::InvalidSampleTable(e.reason().into()))?;
        let mut plan = VideoPresentation::try_new(skip, span)?;
        plan.check_span(u128::from(media_span.get()))?;
        plan.media_span = Some(media_span);
        let audio = if let Some(start) = audio {
            let video = i128::from(self.first_dts_ns)
                + i128::from(skip)
                + rescale_signed_ticks_to_ns(
                    self.first,
                    NonZeroU32::new(VIDEO_TIMESCALE).unwrap(),
                )?;
            let audible = i128::from(start.dts_ns)
                + rescale_signed_ticks_to_ns(
                    i128::from(start.presentation.map_or(0, |p| p.skip_samples)),
                    start.timescale,
                )?;
            let delay = u64::try_from(video.abs_diff(audible))
                .map_err(|_| Mp4AdapterError::InvalidSampleTable("track delay overflow".into()))?;
            Some((start.timescale, delay))
        } else {
            None
        };
        plan.movie_timescale(audio)?;
        Ok(plan)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct AudioEdit {
    pub(super) media_time: i64,
    pub(super) skip_ns: i128,
    pub(super) duration: Option<NonZeroU64>,
}

pub(super) fn presentation_delay(
    start_ns: i128,
    movie_start_ns: i128,
    scale: NonZeroU32,
) -> Mp4AdapterResult<u64> {
    let delay = start_ns
        .checked_sub(movie_start_ns)
        .and_then(|ns| u64::try_from(ns).ok())
        .ok_or_else(|| Mp4AdapterError::InvalidSampleTable("track delay overflow".into()))?;
    Ok(rescale_ns_to_ticks(delay, scale.get()))
}

/// Media time is measured in track ticks. Delay and duration use the movie
/// clock and must retain the sample precision of an explicit audio trim.
pub(super) fn edit_box(delay: u64, duration: u64, media_time: i64) -> EditBox {
    let use_v1 = delay > u64::from(u32::MAX)
        || duration > u64::from(u32::MAX)
        || media_time > i64::from(i32::MAX);
    let mut entries = Vec::with_capacity(2);
    if delay != 0 {
        entries.push(EditListEntry {
            segment_duration: delay,
            media_time: -1,
            media_rate_integer: 1,
            media_rate_fraction: 0,
        });
    }
    entries.push(EditListEntry {
        segment_duration: duration,
        media_time,
        media_rate_integer: 1,
        media_rate_fraction: 0,
    });
    let elst = EditListBox {
        full_header: FullBoxHeader::new(u8::from(use_v1), 0),
        entries,
    };
    EditBox { elst: Some(elst) }
}

#[inline]
pub(super) fn rescale_ns_to_ticks(ns: u64, timescale: u32) -> u64 {
    let scaled = ((u128::from(ns) * u128::from(timescale)) + 500_000_000) / 1_000_000_000;
    u64::try_from(scaled).unwrap_or(u64::MAX)
}

#[inline]
pub(crate) fn rescale_ticks_to_ns(ticks: u64, timescale: u32) -> u64 {
    let ts = u128::from(timescale.max(1));
    let scaled = (u128::from(ticks) * 1_000_000_000u128 + (ts / 2)) / ts;
    u64::try_from(scaled).unwrap_or(u64::MAX)
}

#[inline]
pub(super) fn rescale_signed_ticks_to_ns(
    ticks: i128,
    timescale: NonZeroU32,
) -> Mp4AdapterResult<i128> {
    let ts = i128::from(timescale.get());
    let num = ticks.checked_mul(1_000_000_000).ok_or_else(|| {
        Mp4AdapterError::InvalidSampleTable("timestamp tick conversion overflow".into())
    })?;
    let half = ts / 2;
    let rounded = if num >= 0 {
        num.checked_add(half)
    } else {
        num.checked_sub(half)
    }
    .ok_or_else(|| {
        Mp4AdapterError::InvalidSampleTable("timestamp tick conversion overflow".into())
    })?;
    Ok(rounded / ts)
}

#[inline]
pub(super) fn rescale_signed_ns_to_ticks(delta_ns: i128, timescale: u32) -> i64 {
    let num = delta_ns * i128::from(timescale);
    let scaled = if num >= 0 {
        (num + 500_000_000) / 1_000_000_000
    } else {
        (num - 500_000_000) / 1_000_000_000
    };
    i64::try_from(scaled).unwrap_or(if scaled >= 0 { i64::MAX } else { i64::MIN })
}

pub(super) const DEFAULT_VIDEO_STEP_NS: u64 = 33_333_333;
const MAX_SAMPLE_STEP_NS: u64 = 10_000_000_000;

/// The only estimate we need is the duration of a video sample without lookahead.
/// A repeated outlier establishes a new frame rate. A single short VFR
/// interval must not turn the next ordinary interval into a missing frame.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Cadence {
    pub(crate) last_ns: Option<u64>,
    pub(super) duration: Option<VideoDuration>,
    step_ns: Option<u64>,
    candidate_ns: Option<u64>,
}

impl Cadence {
    pub(crate) fn step_ns(self) -> u64 {
        self.duration
            .map_or_else(|| self.estimated_step_ns(), |d| d.0.get())
    }

    fn estimated_step_ns(self) -> u64 {
        // For an unbounded tail use the latest continuous interval, even
        // when a shorter interval is still provisional for gap detection.
        // A suspected pause must never extend the preceding picture.
        let step = self.step_ns.unwrap_or(DEFAULT_VIDEO_STEP_NS);
        self.candidate_ns.map_or(step, |delta| step.min(delta))
    }

    /// A forced discontinuity cannot establish a new frame rate. Keep
    /// the incoming sample's own duration and reset just the estimate.
    pub(crate) fn keep_rate_from(&mut self, previous: Self) {
        self.step_ns = previous.step_ns;
        self.candidate_ns = previous.candidate_ns;
    }

    /// A long VFR sample need not imply missing media. Conversion
    /// of adjacent source tick positions may differ by one ns.
    pub(super) fn covers(self, delta_ns: u64) -> bool {
        self.duration
            .is_some_and(|d| delta_ns <= d.0.get().saturating_add(1))
    }

    pub(super) fn after(self, dts_ns: u64, duration: Option<VideoDuration>) -> (Self, bool) {
        let mut next = Self {
            last_ns: Some(dts_ns),
            duration,
            ..self
        };
        let Some(previous) = self.last_ns else {
            return (next, false);
        };
        let Some(delta) = dts_ns.checked_sub(previous).filter(|d| *d > 0) else {
            return (Self { duration, ..self }, false);
        };
        next.candidate_ns = None;
        let covered = self.covers(delta);
        if delta > MAX_SAMPLE_STEP_NS {
            return (next, !covered);
        }
        if let Some(step) = self.step_ns {
            let gap = !covered && delta >= step * 2;
            // Keep the actual DTS delta as lookahead. Only the prediction
            // for a future sample needs confirmation of a faster cadence.
            let shorter = delta < step - step / 4;
            if (gap || shorter)
                && !self.candidate_ns.is_some_and(|prev| {
                    (prev < step) == shorter && prev.abs_diff(delta) <= prev.min(delta) / 4
                })
            {
                next.candidate_ns = Some(delta);
                return (next, gap);
            }
        }
        next.step_ns = Some(delta);
        (next, false)
    }

    pub(super) fn step_ticks(self, timescale: u32) -> u32 {
        // A flushed prefix can end before the most recently observed
        // sample. Its own explicit duration is attached to the sample.
        rescale_ns_to_ticks(self.estimated_step_ns(), timescale).max(1) as u32
    }
}

pub(super) struct SampleTimings {
    pub(super) durations: Vec<u32>,
    pub(super) ctts: Option<(bool, Vec<i64>)>,
    pub(super) total_duration: u64,
}

impl SampleTimings {
    /// Use the same deltas and composition offsets as stts/ctts, including
    /// in a reordered tail. A linear track without an override needs no scan.
    pub(super) fn presentation_bounds(
        &mut self,
        media_span: Option<NonZeroU64>,
    ) -> Mp4AdapterResult<(i128, i128)> {
        if self.ctts.is_none() && media_span.is_none() {
            return Ok((0, i128::from(self.total_duration)));
        }
        let mut first = i128::MAX;
        let mut end = i128::MIN;
        let mut latest = i128::MIN;
        let mut last = i128::MIN;
        let mut dts = 0;
        for (index, &duration) in self.durations.iter().enumerate() {
            let offset = self.ctts.as_ref().map_or(0, |(_, offsets)| offsets[index]);
            let pts = dts + i128::from(offset);
            first = first.min(pts);
            if pts >= latest {
                latest = pts;
                end = pts + i128::from(duration);
            }
            last = pts;
            dts += i128::from(duration);
        }
        if let Some(span) = media_span {
            let invalid = || {
                Mp4AdapterError::InvalidSampleTable(
                    "video composition end is inconsistent with the selected samples".into(),
                )
            };
            end = first
                .checked_add(i128::from(span.get()))
                .filter(|&v| v > latest)
                .ok_or_else(invalid)?;
            // ISO/IEC 14496-12 §8.6.1.2.3 only ties the final STTS delta
            // to mdhd when the last decode sample also presents last.
            if last == latest {
                let duration = self.durations.last_mut().ok_or_else(invalid)?;
                let delta = u32::try_from(end - latest).map_err(|_| invalid())?;
                self.total_duration = self
                    .total_duration
                    .checked_sub(u64::from(*duration))
                    .and_then(|t| t.checked_add(u64::from(delta)))
                    .ok_or_else(invalid)?;
                *duration = delta;
            }
        }
        Ok((first, end))
    }
}

/// A track's final sample takes the following DTS when continuous, otherwise
/// its intrinsic packet duration or the established video cadence.
pub(super) fn compute_sample_timings(
    samples: &[(u64, i64, Option<u32>)],
    fallback_dur: u32,
    next_dts_ticks: Option<u64>,
) -> Mp4AdapterResult<SampleTimings> {
    let mut durations = Vec::with_capacity(samples.len());
    for idx in 0..samples.len() {
        let dur = if idx + 1 < samples.len() {
            let delta = samples[idx + 1].0.saturating_sub(samples[idx].0);
            u32::try_from(delta).map_err(|_| {
                Mp4AdapterError::InvalidSampleTable(format!(
                    "sample decode delta {delta} exceeds u32::MAX"
                ))
            })?
        } else if let Some(next_dts) = next_dts_ticks {
            let delta = next_dts.saturating_sub(samples[idx].0);
            u32::try_from(delta).map_err(|_| {
                Mp4AdapterError::InvalidSampleTable(format!(
                    "sample decode delta {delta} exceeds u32::MAX"
                ))
            })?
        } else if let Some(intrinsic) = samples[idx].2 {
            intrinsic.max(1)
        } else {
            fallback_dur
        };
        durations.push(dur);
    }

    let total_duration = durations.iter().try_fold(0u64, |acc, &d| {
        acc.checked_add(u64::from(d)).ok_or_else(|| {
            Mp4AdapterError::InvalidSampleTable("total track duration overflows u64".into())
        })
    })?;
    let mut cts_offsets = Vec::with_capacity(samples.len());
    let mut any_nonzero_cts = false;
    let mut any_negative_cts = false;
    for &(dts, pts, _) in samples {
        let cts = i128::from(pts) - i128::from(dts);
        let cts64 = i64::try_from(cts).map_err(|_| {
            Mp4AdapterError::InvalidSampleTable(format!(
                "sample composition offset {cts} overflows i64"
            ))
        })?;
        if cts64 != 0 {
            any_nonzero_cts = true;
        }
        if cts64 < 0 {
            any_negative_cts = true;
        }
        cts_offsets.push(cts64);
    }

    let ctts = any_nonzero_cts.then_some((any_negative_cts, cts_offsets));
    Ok(SampleTimings {
        durations,
        ctts,
        total_duration,
    })
}

#[cfg(test)]
mod source_clock_tests {
    use super::*;

    #[test]
    fn repeated_clock_agrees_with_every_phase_of_small_coprime_and_shared_periods() {
        // One source tick is p/q destination ticks. Exhaustive enumeration
        // is only a test oracle. Even a denominator near u32::MAX must take
        // constant space and time per input record in production.
        for q in 1u32..=17 {
            for p in 1u32..=7 {
                for period in 1u64..=9 {
                    let origin = 13;
                    let clock = VideoSourceClock::new(
                        NonZeroU32::new(p).unwrap(),
                        NonZeroU32::new(VIDEO_TIMESCALE * q).unwrap(),
                        origin,
                        NonZeroU128::new(period.into()),
                    )
                    .unwrap();
                    let tick = |t: u64| (t * u64::from(p) + u64::from(q / 2)) / u64::from(q);
                    for start in 0..period {
                        for end in start + 1..=period {
                            let phases = (0..u64::from(q)).map(|i| i * period);
                            let safe = phases
                                .clone()
                                .all(|phase| tick(phase + end) > tick(phase + start));
                            for phase in phases {
                                let (a, b) = (phase + start, phase + end);
                                let interval =
                                    clock.interval((origin + a).into(), (origin + b).into());
                                assert_eq!(
                                    interval.is_ok(),
                                    safe,
                                    "{p}/{q} period {period} phase {phase} [{start}, {end})"
                                );
                                if let Ok((ns, len)) = interval {
                                    for (point, actual) in [(a, ns), (b, ns + len.get())] {
                                        assert_eq!(
                                            video_decode_tick(clock.origin_ns, actual, None)
                                                .unwrap(),
                                            tick(point)
                                        );
                                        assert!(
                                            actual.abs_diff(
                                                VideoSourceClock::nanos(
                                                    (origin + point).into(),
                                                    clock.numerator,
                                                    clock.denominator
                                                )
                                                .unwrap()
                                            ) <= 1
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn truncated_source_intervals_advance_at_every_reachable_phase() {
        for q in 10u32..=32 {
            let denominator = NonZeroU32::new(100_000_000 * q).unwrap();
            let nanos = |t: u64| t * 10 / u64::from(q);
            for first in 0u64..4 {
                for period in 1u64..=10 {
                    let clock = VideoSourceClock::new(
                        NonZeroU32::MIN,
                        denominator,
                        first,
                        NonZeroU128::new(period.into()),
                    )
                    .unwrap();
                    for start in first..first + period {
                        for end in start + 1..=first + period {
                            let advances = (0..u64::from(q))
                                .all(|i| nanos(end + i * period) > nanos(start + i * period));
                            let got = clock.nanosecond_interval(start.into(), end.into());
                            assert_eq!(
                                got.is_ok(),
                                advances,
                                "q={q} period={period} [{start}, {end})"
                            );
                            if let Ok((ns, len)) = got {
                                assert_eq!((ns, ns + len.get()), (nanos(start), nanos(end)));
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn large_denominators_and_clock_overflow_are_checked_before_handoff() {
        let n = NonZeroU32::MIN;
        let d = NonZeroU32::MAX;
        let wide = VideoSourceClock::new(n, d, 0, Some(NonZeroU128::MAX)).unwrap();
        assert!(wide.nanosecond_interval(0, u128::MAX).is_err());
        assert!(wide.interval(0, u128::MAX).is_err());
        assert!(wide.nanosecond_interval(0, 5).is_ok());
        let clock = VideoSourceClock::new(n, d, 7, NonZeroU128::new(100_003)).unwrap();
        assert!(clock.interval(7, 47_728).is_err());
        assert!(clock.interval(7, 47_729).is_ok());
        assert!(clock.interval(6, 8).is_err());
        assert!(clock.interval(10, 9).is_err());
        assert!(clock.interval(7, 7).is_err());
        assert!(VideoSourceClock::new(d, n, u64::MAX, None).is_err());
        let clock =
            VideoSourceClock::new(n, NonZeroU32::new(VIDEO_TIMESCALE).unwrap(), 0, None).unwrap();
        let maximum = u128::from(u32::MAX);
        assert!(clock.interval(0, maximum).is_ok());
        assert!(clock.interval(0, maximum + 1).is_err());
        assert!(clock.interval(0, u128::MAX).is_err());
        // The first two truncated durations fit. The third is 1 ns longer.
        let repeated = VideoSourceClock::new(
            n,
            NonZeroU32::new(VIDEO_TIMESCALE).unwrap(),
            0,
            NonZeroU128::new(maximum),
        )
        .unwrap();
        assert!(repeated.interval(0, maximum).is_err());
        assert!(repeated.interval(0, maximum - 1).is_ok());
        let fixed = VideoSourceClock::new(
            n,
            NonZeroU32::new(VIDEO_TIMESCALE).unwrap(),
            0,
            NonZeroU128::new(maximum * 3),
        )
        .unwrap();
        assert!(fixed.interval(0, maximum).is_ok());
    }
}
