use std::num::{NonZeroU32, NonZeroU64};

use mp4_formats::{
    boxes::{EditBox, EditListBox, EditListEntry},
    header::FullBoxHeader,
};

use crate::errors::{Mp4AdapterError, Mp4AdapterResult};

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
    step_ns: Option<u64>,
    candidate_ns: Option<u64>,
}

impl Cadence {
    pub(crate) fn step_ns(self) -> u64 {
        // For an unbounded tail use the latest continuous interval, even
        // when a shorter interval is still provisional for gap detection.
        // A suspected pause must never extend the preceding picture.
        let step = self.step_ns.unwrap_or(DEFAULT_VIDEO_STEP_NS);
        self.candidate_ns.map_or(step, |delta| step.min(delta))
    }

    pub(super) fn after(self, dts_ns: u64) -> (Self, bool) {
        let mut next = Self {
            last_ns: Some(dts_ns),
            ..self
        };
        let Some(previous) = self.last_ns else {
            return (next, false);
        };
        let Some(delta) = dts_ns.checked_sub(previous).filter(|d| *d > 0) else {
            return (self, false);
        };
        next.candidate_ns = None;
        if delta > MAX_SAMPLE_STEP_NS {
            return (next, true);
        }
        if let Some(step) = self.step_ns {
            let gap = delta >= step * 2;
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
        rescale_ns_to_ticks(self.step_ns(), timescale).max(1) as u32
    }
}

pub(super) struct SampleTimings {
    pub(super) durations: Vec<u32>,
    pub(super) ctts: Option<(bool, Vec<i64>)>,
    pub(super) total_duration: u64,
}

impl SampleTimings {
    /// Use the same deltas and composition offsets as stts/ctts, including
    /// in a reordered tail. A track without offsets needs no additional scan.
    pub(super) fn presentation_bounds(&self) -> (i128, i128) {
        let Some((_, offsets)) = &self.ctts else {
            return (0, i128::from(self.total_duration));
        };
        let mut first = i128::MAX;
        let mut end = i128::MIN;
        let mut dts = 0;
        for (&duration, &offset) in self.durations.iter().zip(offsets) {
            let pts = dts + i128::from(offset);
            first = first.min(pts);
            end = end.max(pts + i128::from(duration));
            dts += i128::from(duration);
        }
        (first, end)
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
