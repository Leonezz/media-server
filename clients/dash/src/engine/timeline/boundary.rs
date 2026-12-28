//! Bounded per-track evidence retained across reloads, independent of the fetchable window.
use dash_formats::types::SegmentTemplate;

use super::{
    MediaTime, checked_secs_to_ticks_ceil, checked_secs_to_ticks_round, scale_ticks_round,
};
use crate::{
    engine::selection::Selection,
    errors::{DashClientError, DashClientResult, ManifestError},
};

#[derive(Clone, Copy)]
pub(in crate::engine) struct TrackExtent {
    timescale: u64,
    start_number: u64,
    tail: Tail,
}

#[derive(Clone, Copy)]
enum Tail {
    Fixed {
        pto: u64,
        duration: u64,
    },
    Timeline {
        pto: u64,
        base: u64,
        first_t: u64,
        end: u64,
        next_number: u64,
        repeat: Option<u64>,
        frame_ticks: u64,
    },
}

impl TrackExtent {
    pub(super) fn fixed(tpl: &SegmentTemplate, duration: u64) -> Self {
        Self {
            timescale: tpl.timescale,
            start_number: tpl.start_number,
            tail: Tail::Fixed {
                pto: tpl.presentation_time_offset.unwrap_or(0),
                duration,
            },
        }
    }

    pub(in crate::engine) fn from_template(tpl: &SegmentTemplate) -> Option<Self> {
        if !tpl.timeline.is_empty() {
            let pto = tpl.presentation_time_offset.unwrap_or(0);
            let mut cur_t: Option<u64> = None;
            let mut end = tpl.timeline[0].t.unwrap_or(pto);
            let mut next_number = tpl.start_number;
            for (i, entry) in tpl.timeline.iter().enumerate() {
                let d = entry.d?;
                let t0 = entry.t.or(cur_t).unwrap_or(pto);
                let count = match entry.r.unwrap_or(0) {
                    r if r >= 0 => (r as u64).saturating_add(1),
                    _ => match tpl.timeline.get(i + 1).and_then(|n| n.t) {
                        Some(nt) if d > 0 && nt >= t0 => (nt - t0) / d,
                        _ => 1,
                    },
                };
                let next_t = t0.saturating_add(count.saturating_mul(d));
                cur_t = Some(next_t);
                end = end.max(next_t);
                next_number = next_number.saturating_add(count);
            }
            Some(Self::timeline(tpl, pto, end, next_number, 0))
        } else {
            tpl.duration
                .filter(|&d| d > 0)
                .map(|dur| Self::fixed(tpl, dur))
        }
    }

    pub(super) fn timeline(
        tpl: &SegmentTemplate,
        base: u64,
        end: u64,
        next_number: u64,
        frame_ticks: u64,
    ) -> Self {
        let pto = tpl.presentation_time_offset.unwrap_or(0);
        let first_t = tpl.timeline.first().and_then(|s| s.t).unwrap_or(pto);
        let repeat = tpl
            .timeline
            .last()
            .filter(|s| s.r.is_some_and(|r| r < 0))
            .and_then(|s| s.d);
        Self {
            timescale: tpl.timescale,
            start_number: tpl.start_number,
            tail: Tail::Timeline {
                pto,
                base,
                first_t,
                end,
                next_number,
                repeat,
                frame_ticks: tpl
                    .timeline
                    .last()
                    .and_then(|s| s.d)
                    .map_or(0, |d| frame_ticks.min(d)),
            },
        }
    }

    pub(in crate::engine) fn self_origin(self) -> MediaTime {
        let ticks = match self.tail {
            Tail::Fixed { pto, .. } => pto,
            Tail::Timeline { base, .. } => base,
        };
        MediaTime {
            ticks,
            timescale: self.timescale.max(1),
        }
    }

    pub(in crate::engine) fn unanchored_epoch(self) -> Option<MediaTime> {
        match self.tail {
            Tail::Timeline { pto, base, .. } if base > pto && self.timescale > 0 => {
                Some(MediaTime {
                    ticks: base - pto,
                    timescale: self.timescale,
                })
            }
            _ => None,
        }
    }

    pub(in crate::engine) fn origin(self, tpl: &SegmentTemplate) -> Option<u64> {
        if tpl.timescale == 0 || self.timescale == 0 {
            return None;
        }
        if let Some(explicit_pto) = tpl.presentation_time_offset {
            return Some(explicit_pto);
        }
        match self.tail {
            Tail::Fixed { .. } => Some(0),
            Tail::Timeline { pto, base, .. } => {
                let delta = base.saturating_sub(pto);
                scale_ticks_round(delta, self.timescale, tpl.timescale)
            }
        }
    }

    pub(in crate::engine) fn can_continue_to(
        self,
        old: &SegmentTemplate,
        next: &SegmentTemplate,
    ) -> bool {
        if next.start_number < self.start_number {
            return false;
        }
        match self.tail {
            Tail::Fixed { duration, .. } => {
                next.timeline.is_empty() && next.duration.is_none_or(|d| d == duration)
            }
            Tail::Timeline {
                pto,
                first_t,
                end,
                next_number,
                repeat,
                ..
            } => {
                if next.duration.is_some() && next.timeline.is_empty() {
                    return false;
                }
                let Some(first_entry) = next.timeline.first() else {
                    return true;
                };
                let next_first_t = first_entry.t.unwrap_or(pto);
                // Monotone endpoints alone cannot distinguish a new Period with
                // reused numbers. Check the actual timestamp at the overlap.
                if next_first_t < first_t
                    || (next.start_number == self.start_number && next_first_t != first_t)
                    || (next.start_number >= next_number && next_first_t < end)
                    || (next.start_number < next_number
                        && timeline_start_at(old, next.start_number)
                            .is_some_and(|t| t != next_first_t))
                {
                    return false;
                }
                if repeat.is_some() {
                    return true;
                }
                let mut cur_t: Option<u64> = None;
                let mut next_end = next_first_t;
                let mut exclusive_num = next.start_number;
                for entry in &next.timeline {
                    let Some(d) = entry.d else {
                        return false;
                    };
                    let r = entry.r.unwrap_or(0);
                    if r < 0 {
                        return true;
                    }
                    let count = (r as u64).saturating_add(1);
                    let t0 = entry.t.or(cur_t).unwrap_or(pto);
                    let end_t = t0.saturating_add(count.saturating_mul(d));
                    cur_t = Some(end_t);
                    next_end = next_end.max(end_t);
                    exclusive_num = exclusive_num.saturating_add(count);
                }
                next_end >= end && exclusive_num >= next_number
            }
        }
    }

    /// Exact for fixed durations and open repeats. A truncated, incrementally
    /// published timeline only proves the first unseen number, never its duration.
    pub(in crate::engine) fn settled_through(
        self,
        duration_secs: f64,
    ) -> DashClientResult<Option<u64>> {
        let overflow = || DashClientError::InvalidManifest(ManifestError::PeriodNumberOverflow);
        let last = match self.tail {
            Tail::Fixed { duration, .. } => {
                let ticks = checked_secs_to_ticks_ceil(duration_secs, self.timescale)?;
                let count = ticks.div_ceil(duration).max(1);
                self.start_number
                    .checked_add(count - 1)
                    .ok_or_else(overflow)?
            }
            Tail::Timeline {
                base,
                end,
                next_number,
                repeat,
                frame_ticks,
                ..
            } => {
                let ticks = checked_secs_to_ticks_round(duration_secs, self.timescale)?;
                let bound = base
                    .checked_add(ticks)
                    .ok_or(DashClientError::InvalidManifest(
                        ManifestError::PeriodDurationOverflow,
                    ))?;
                let remainder = bound.saturating_sub(end);
                if remainder == 0 || (repeat.is_none() && remainder < frame_ticks) {
                    return Ok((next_number > self.start_number).then(|| next_number - 1));
                }
                let missing = repeat.map_or(1, |d| remainder.div_ceil(d));
                next_number.checked_add(missing - 1).ok_or_else(overflow)?
            }
        };
        Ok(Some(last))
    }
}

/// Locate one number in a previously validated timeline without expanding repeats.
fn timeline_start_at(tpl: &SegmentTemplate, number: u64) -> Option<u64> {
    let mut remaining = number.checked_sub(tpl.start_number)?;
    let mut time = tpl.presentation_time_offset.unwrap_or(0);
    for (i, entry) in tpl.timeline.iter().enumerate() {
        let d = entry.d?;
        time = entry.t.unwrap_or(time);
        let count = match entry.r.unwrap_or(0) {
            r if r >= 0 => r as u64 + 1,
            _ => match tpl.timeline.get(i + 1).and_then(|next| next.t) {
                Some(next) => next.checked_sub(time)?.checked_div(d)?,
                None => return time.checked_add(remaining.checked_mul(d)?),
            },
        };
        if remaining < count {
            return time.checked_add(remaining.checked_mul(d)?);
        }
        remaining -= count;
        time = time.checked_add(count.checked_mul(d)?)?;
    }
    None
}

fn min_timeline_d(tpl: &SegmentTemplate) -> Option<u64> {
    tpl.timeline
        .iter()
        .filter_map(|s| s.d)
        .filter(|&d| d > 0)
        .min()
}

/// Fallback sub-segment frame rounding bound (`<= 50ms` AND strictly `< min_seg_d / 2`)
/// when `@frameRate` / `@audioSamplingRate` is omitted.
fn fallback_subsegment_ticks(tpl: &SegmentTemplate) -> u64 {
    let fifty_ms = u64::try_from((u128::from(tpl.timescale) * 50) / 1000).unwrap_or(0);
    match min_timeline_d(tpl) {
        Some(min_d) => fifty_ms.min(min_d / 2),
        None => fifty_ms,
    }
}

fn observable_audio_cadence(
    tpl: &SegmentTemplate,
    candidates: &[u64],
    declared_aac: bool,
) -> Option<u64> {
    if !(7350..=192000).contains(&tpl.timescale) {
        return None;
    }
    candidates.iter().copied().find(|&d| {
        // An AAC declaration and sample-aligned durations are evidence even
        // when only one run remains. Otherwise require observable variation.
        (declared_aac
            || tpl.timeline.windows(2).any(|pair| {
                pair[0]
                    .d
                    .zip(pair[1].d)
                    .is_some_and(|(a, b)| a.abs_diff(b) == d)
            }))
            && tpl
                .timeline
                .iter()
                .all(|s| s.d.is_some_and(|duration| duration.is_multiple_of(d)))
    })
}

/// Rounding is strictly less than one sample/frame, expressed in the template's clock.
pub(super) fn frame_ticks(source: &Selection<'_>) -> u64 {
    let Selection {
        aset,
        rep,
        template: ref tpl,
    } = *source;
    let scale = u128::from(tpl.timescale);
    if !source.audio_only() {
        let Some(rate) = rep.frame_rate.as_deref().or(aset.frame_rate.as_deref()) else {
            return fallback_subsegment_ticks(tpl);
        };
        let (num, den) = rate.split_once('/').unwrap_or((rate, "1"));
        let (Ok(num), Ok(den)) = (num.parse::<u32>(), den.parse::<u32>()) else {
            return fallback_subsegment_ticks(tpl);
        };
        if num == 0 || den == 0 {
            return fallback_subsegment_ticks(tpl);
        }
        return u64::try_from((scale * u128::from(den)).div_ceil(u128::from(num))).unwrap_or(0);
    }

    let codec = rep.codecs.as_deref().or(aset.codecs.as_deref());
    let codec_lc = codec.map(str::to_ascii_lowercase);
    // Use the fastest declared rate for the strictest frame-rounding bound.
    let sampling_rate = rep
        .audio_sampling_rate
        .or(aset.audio_sampling_rate)
        .map(|rate| rate.maximum());
    if let Some(mpeg) = source.mpeg_audio() {
        let Some((rate, samples)) = sampling_rate
            .and_then(|rate| mpeg.samples_per_frame(rate).map(|samples| (rate, samples)))
        else {
            return fallback_subsegment_ticks(tpl);
        };
        return u64::try_from((u128::from(samples) * scale).div_ceil(u128::from(rate)))
            .unwrap_or(0);
    }
    if codec_lc.as_deref() == Some("ac-3") {
        // Each AC-3 sync frame carries six 256-sample blocks. A template's
        // timescale can differ from the sample rate (e.g. milliseconds).
        return match sampling_rate {
            Some(rate) if rate > 0 => {
                u64::try_from((1536 * scale).div_ceil(u128::from(rate))).unwrap_or(0)
            }
            _ => fallback_subsegment_ticks(tpl),
        };
    }
    if codec_lc
        .as_deref()
        .is_some_and(|c| c == "opus" || c.starts_with("opus."))
    {
        let sixty_ms = u64::try_from((scale * 60) / 1000).unwrap_or(0);
        let twenty_ms = u64::try_from(scale / 50).unwrap_or(0);
        return match min_timeline_d(tpl) {
            Some(min_d) => sixty_ms.min(min_d / 2),
            None => twenty_ms,
        };
    }

    let is_he_aac = codec_lc
        .as_deref()
        .is_some_and(|c| c.starts_with("mp4a.40.5") || c.starts_with("mp4a.40.29"));
    let is_aac = is_he_aac
        || codec_lc
            .as_deref()
            .is_some_and(|c| c == "mp4a.40.2" || c.starts_with("mp4a"));

    if let Some(rate) = sampling_rate.filter(|&rate| is_aac && rate != 0) {
        let rate_u = u128::from(rate);
        let aligned = |samples: u128| {
            tpl.timeline.iter().all(|s| {
                s.d.is_some_and(|d| (u128::from(d) * rate_u).is_multiple_of(samples * scale))
            })
        };
        let samples: u128 = if is_he_aac && rate >= 32_000 {
            if aligned(1920) && !aligned(2048) {
                1920
            } else {
                2048
            }
        } else if aligned(1024) && !aligned(960) {
            1024
        } else {
            960
        };
        return u64::try_from(samples * scale / rate_u).unwrap_or(0);
    }

    if sampling_rate.is_none_or(|rate| u64::from(rate) == tpl.timescale) {
        let candidates: &[u64] = if is_he_aac {
            &[1920, 2048, 960, 1024]
        } else {
            &[960, 1024]
        };
        if let Some(observed) = observable_audio_cadence(tpl, candidates, is_aac) {
            return observed;
        }
    }

    fallback_subsegment_ticks(tpl)
}
