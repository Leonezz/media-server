//! Bounded per-track evidence retained across reloads, independent of the fetchable window.
use dash_formats::types::SegmentTemplate;

use super::{checked_secs_to_ticks_ceil, checked_secs_to_ticks_round};
use crate::{
    engine::selection::Selection,
    errors::{DashClientError, DashClientResult},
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
        duration: u64,
    },
    Timeline {
        pto: u64,
        base: u64,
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
            tail: Tail::Fixed { duration },
        }
    }

    pub(super) fn timeline(
        tpl: &SegmentTemplate,
        base: u64,
        end: u64,
        next_number: u64,
        frame_ticks: u64,
    ) -> Self {
        let repeat = tpl
            .timeline
            .last()
            .filter(|s| s.r.is_some_and(|r| r < 0))
            .map(|s| s.d);
        Self {
            timescale: tpl.timescale,
            start_number: tpl.start_number,
            tail: Tail::Timeline {
                pto: tpl.presentation_time_offset.unwrap_or(0),
                base,
                end,
                next_number,
                repeat,
                frame_ticks: tpl.timeline.last().map_or(0, |s| frame_ticks.min(s.d)),
            },
        }
    }

    pub(super) fn origin(self, tpl: &SegmentTemplate) -> Option<u64> {
        match self.tail {
            Tail::Timeline { pto, base, .. }
                if self.timescale == tpl.timescale
                    && pto == tpl.presentation_time_offset.unwrap_or(0) =>
            {
                Some(base)
            }
            _ => None,
        }
    }

    /// Exact for fixed durations and open repeats. A truncated, incrementally
    /// published timeline only proves the first unseen number, never its duration.
    pub(in crate::engine) fn settled_through(
        self,
        duration_secs: f64,
    ) -> DashClientResult<Option<u64>> {
        let overflow = || DashClientError::InvalidManifest("Period segment number overflow");
        let last = match self.tail {
            Tail::Fixed { duration } => {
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
                        "<SegmentTimeline> Period duration ticks overflow",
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

/// Rounding is strictly less than one sample, expressed in the template's clock.
/// Without an advertised rate or a recognizable cadence, do not guess a time tolerance.
pub(super) fn frame_ticks(source: Selection<'_>) -> u64 {
    let Selection {
        aset,
        rep,
        template: tpl,
    } = source;
    let scale = u128::from(tpl.timescale);
    if !source.audio_only() {
        let Some(rate) = rep.frame_rate.as_deref() else {
            return 0;
        };
        let (num, den) = rate.split_once('/').unwrap_or((rate, "1"));
        let (Ok(num), Ok(den)) = (num.parse::<u32>(), den.parse::<u32>()) else {
            return 0;
        };
        return u64::try_from(
            (scale * u128::from(den))
                .checked_div(u128::from(num))
                .unwrap_or(0),
        )
        .unwrap_or(0);
    }
    let codec = rep.codecs.as_deref().or(aset.codecs.as_deref());
    if codec.is_some_and(|name| !name.eq_ignore_ascii_case("mp4a.40.2")) {
        return 0;
    }
    let Some(rate) = rep
        .audio_sampling_rate
        .filter(|&rate| codec.is_some() && rate != 0)
    else {
        // Some MPDs only expose the audio sample clock. Consecutive segment
        // durations differing by one AAC frame make that cadence observable.
        if !(7350..=192000).contains(&tpl.timescale)
            || rep
                .audio_sampling_rate
                .is_some_and(|rate| u64::from(rate) != tpl.timescale)
        {
            return 0;
        }
        return [960, 1024]
            .into_iter()
            .find(|&d| {
                tpl.timeline
                    .windows(2)
                    .any(|pair| pair[0].d.abs_diff(pair[1].d) == d)
                    && tpl.timeline.iter().all(|s| s.d.is_multiple_of(d))
            })
            .unwrap_or(0);
    };
    let rate = u128::from(rate);
    let aligned = |samples: u128| {
        tpl.timeline
            .iter()
            .all(|s| (u128::from(s.d) * rate).is_multiple_of(samples * scale))
    };
    // AAC-LC can signal 960 or 1024 samples. Use the shorter bound when ambiguous.
    let samples = if aligned(1024) && !aligned(960) {
        1024
    } else {
        960
    };
    u64::try_from(samples * scale / rate).unwrap_or(0)
}
