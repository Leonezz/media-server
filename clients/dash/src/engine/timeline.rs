//! Bound fixed-duration and SegmentTimeline expansion before allocating requests.
use chrono::DateTime;
use dash_formats::{
    mpd::Mpd,
    types::{MpdType, SegmentTemplate, UtcTiming},
};

use super::{
    MAX_DYNAMIC_WINDOW_SEGMENTS, MAX_MANIFEST_EXPANDED_SEGMENTS, TrackSchedule,
    selection::{Selection, select_representations_for},
};
use crate::errors::{DashClientError, DashClientResult, ManifestError};

mod boundary;
pub(super) use boundary::TrackExtent;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::engine) struct MediaTime {
    pub(in crate::engine) ticks: u64,
    pub(in crate::engine) timescale: u64,
}

impl MediaTime {
    /// Keep the same integer rounding as the fMP4 sample clock. Even a
    /// u64 tick count at 1 Hz fits in i128 nanoseconds.
    pub(in crate::engine) fn as_ns(self) -> i128 {
        i128::from(self.ticks) * 1_000_000_000 / i128::from(self.timescale.max(1))
    }

    #[inline]
    pub(in crate::engine) fn cmp_rational(self, other: Self) -> std::cmp::Ordering {
        (u128::from(self.ticks) * u128::from(other.timescale.max(1)))
            .cmp(&(u128::from(other.ticks) * u128::from(self.timescale.max(1))))
    }

    #[inline]
    pub(in crate::engine) fn max_rational(self, other: Self) -> Self {
        if self.cmp_rational(other) == std::cmp::Ordering::Less {
            other
        } else {
            self
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::engine) struct MediaInterval {
    pub(in crate::engine) start_ticks: u64,
    pub(in crate::engine) end_ticks: u64,
    pub(in crate::engine) timescale: u64,
}

impl MediaInterval {
    #[inline]
    pub(in crate::engine) fn start(self) -> MediaTime {
        MediaTime {
            ticks: self.start_ticks,
            timescale: self.timescale,
        }
    }

    #[inline]
    pub(in crate::engine) fn end(self) -> MediaTime {
        MediaTime {
            ticks: self.end_ticks,
            timescale: self.timescale,
        }
    }

    #[inline]
    pub(in crate::engine) fn covers(self, target: MediaTime) -> bool {
        self.start().cmp_rational(target) != std::cmp::Ordering::Greater
            && target.cmp_rational(self.end()) == std::cmp::Ordering::Less
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::engine) struct ExpandedSegment {
    pub(in crate::engine) number: u64,
    pub(in crate::engine) raw_time: u64,
    pub(in crate::engine) interval: MediaInterval,
}

pub(in crate::engine) fn scale_ticks_round(ticks: u64, from_ts: u64, to_ts: u64) -> Option<u64> {
    if from_ts == 0 || to_ts == 0 {
        return None;
    }
    if from_ts == to_ts || ticks == 0 {
        return Some(ticks);
    }
    let num = u128::from(ticks) * u128::from(to_ts) + u128::from(from_ts) / 2;
    u64::try_from(num / u128::from(from_ts)).ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PeriodOrigin {
    PtoAnchored,
    Unanchored(MediaTime),
}

impl PeriodOrigin {
    pub(super) fn origin_for(self, tpl: &SegmentTemplate) -> u64 {
        if let Some(pto) = tpl.presentation_time_offset {
            return pto;
        }
        match self {
            Self::PtoAnchored => 0,
            Self::Unanchored(epoch) => {
                scale_ticks_round(epoch.ticks, epoch.timescale, tpl.timescale).unwrap_or(0)
            }
        }
    }
}

/// Prefer the default zero PTO unless every selected track needs a shared
/// media epoch to fit the Period or the clock of an open live timeline.
pub(super) fn resolve_period_origin(
    clock: PeriodClock,
    primary: &Selection<'_>,
    audio: Option<&Selection<'_>>,
    prior_primary: Option<TrackExtent>,
) -> PeriodOrigin {
    let mut min_unanchored: Option<MediaTime> = None;
    let mut saw_slid_without_zero = false;
    for sel in [Some(primary), audio].into_iter().flatten() {
        let tpl = &sel.template;
        if tpl.presentation_time_offset.is_some() {
            return PeriodOrigin::PtoAnchored;
        }
        if !tpl.timeline.is_empty() {
            if tpl.timescale == 0 {
                return PeriodOrigin::PtoAnchored;
            }
            let first = &tpl.timeline[0];
            let first_t = first.t.unwrap_or(0);
            if tpl.start_number <= 1 {
                // The missing first GOP in a 0-based sliding window can be
                // arbitrarily longer than the first retained one. Its length
                // gives no evidence that the media epoch has changed.
                let start = first_t as f64 / tpl.timescale as f64;
                let open = tpl
                    .timeline
                    .last()
                    .is_some_and(|s| s.r.is_some_and(|r| r < 0));
                let outside_period = clock.duration.is_some_and(|end| start >= end);
                let ahead_of_clock = (open || clock.duration.is_none())
                    && clock.elapsed.is_some_and(|now| now >= 0.0 && start > now);
                if first_t == 0 || (!outside_period && !ahead_of_clock) {
                    return PeriodOrigin::PtoAnchored;
                }
                let candidate = MediaTime {
                    ticks: first_t,
                    timescale: tpl.timescale,
                };
                min_unanchored = Some(match min_unanchored {
                    Some(cur) if cur.cmp_rational(candidate) != std::cmp::Ordering::Greater => cur,
                    _ => candidate,
                });
            } else {
                saw_slid_without_zero = true;
            }
        } else if tpl.duration.is_some() {
            return PeriodOrigin::PtoAnchored;
        }
    }
    if saw_slid_without_zero {
        return match prior_primary.and_then(TrackExtent::unanchored_epoch) {
            Some(epoch) => PeriodOrigin::Unanchored(epoch),
            None => PeriodOrigin::PtoAnchored,
        };
    }
    match min_unanchored {
        Some(epoch) => PeriodOrigin::Unanchored(epoch),
        None => match prior_primary.and_then(TrackExtent::unanchored_epoch) {
            Some(epoch) => PeriodOrigin::Unanchored(epoch),
            None => PeriodOrigin::PtoAnchored,
        },
    }
}

pub(super) fn try_abs_period_start_secs(
    mpd: &Mpd,
    period_idx: usize,
    base_offset_secs: Option<f64>,
) -> Option<f64> {
    let mut acc = base_offset_secs;
    for (idx, p) in mpd.periods.iter().enumerate() {
        if let Some(start) = p.start {
            acc = start.as_secs_f64();
        }
        if idx == period_idx {
            return acc;
        }
        acc = match (acc, p.duration) {
            (Some(s), Some(dur)) => Some(s + dur.as_secs_f64()?),
            _ => None,
        };
    }
    acc
}

pub(super) fn period_bound_duration_secs(
    mpd: &Mpd,
    period_idx: usize,
    base_offset_secs: Option<f64>,
) -> Option<f64> {
    let period = mpd.periods.get(period_idx)?;
    if let Some(dur) = period.duration {
        return dur.as_secs_f64();
    }
    let start_secs = try_abs_period_start_secs(mpd, period_idx, base_offset_secs)?;
    if let Some(next_p) = mpd.periods.get(period_idx + 1)
        && let Some(next_start) = next_p.start
    {
        let diff = next_start.as_secs_f64()? - start_secs;
        if diff > 0.0 {
            return Some(diff);
        }
    }
    if period_idx + 1 == mpd.periods.len()
        && let Some(total) = mpd.media_presentation_duration
    {
        let diff = total.as_secs_f64()? - start_secs;
        if diff > 0.0 {
            return Some(diff);
        }
    }
    None
}

pub(super) fn parse_rfc3339_ms(raw: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(raw.trim())
        .ok()
        .map(|dt| dt.timestamp_millis())
}

/// Wall clock for the current presentation only. A cached MPD may repeat
/// the same direct timestamp, so continue from the initial observation
/// until a new timestamp is advertised. Never use this for I/O deadlines.
#[derive(Clone, Copy)]
pub(super) struct DirectUtc {
    advertised_ms: i64,
    observed_ms: i64,
}

impl DirectUtc {
    pub(super) fn project(previous: Option<Self>, mpd: &Mpd, local_ms: i64) -> (Option<Self>, i64) {
        if mpd.mpd_type != MpdType::Dynamic {
            return (None, local_ms);
        }
        let Some(advertised_ms) = mpd
            .utc_timings
            .iter()
            .filter(|utc| utc.scheme_id_uri == UtcTiming::DIRECT_2014)
            .filter_map(|utc| utc.value.as_deref())
            .find_map(parse_rfc3339_ms)
        else {
            return (None, local_ms);
        };
        let anchor = previous
            .filter(|a| {
                a.advertised_ms == advertised_ms && a.observed_ms > 0 && local_ms >= a.observed_ms
            })
            .unwrap_or(Self {
                advertised_ms,
                observed_ms: local_ms,
            });
        let elapsed_ms = local_ms.saturating_sub(anchor.observed_ms);
        (Some(anchor), advertised_ms.saturating_add(elapsed_ms))
    }
}

pub(super) fn mpd_elapsed_since_ast_ns(mpd: &Mpd, now_unix_ms: i64) -> Option<i128> {
    let ast_ms = mpd
        .availability_start_time
        .as_deref()
        .and_then(parse_rfc3339_ms)?;
    let ref_ms = if now_unix_ms > 0 {
        now_unix_ms
    } else {
        mpd.publish_time
            .as_deref()
            .and_then(parse_rfc3339_ms)
            .unwrap_or(ast_ms)
    };
    Some((i128::from(ref_ms) - i128::from(ast_ms)) * 1_000_000)
}

/// Compare MPD boundaries at the media clock's nanosecond precision. This
/// avoids splitting an exact edge such as 9.2 s - 6.2 s across two values.
pub(super) fn period_boundary_ns(seconds: f64) -> i128 {
    (seconds * 1_000_000_000.0).round() as i128
}

pub(super) fn period_elapsed_secs(
    mpd: &Mpd,
    period_idx: usize,
    now_unix_ms: i64,
    base_offset_secs: Option<f64>,
) -> Option<f64> {
    let elapsed_since_ast = mpd_elapsed_since_ast_ns(mpd, now_unix_ms)?;
    let period_start = try_abs_period_start_secs(mpd, period_idx, base_offset_secs)?;
    Some(
        elapsed_since_ast.saturating_sub(period_boundary_ns(period_start)) as f64 / 1_000_000_000.0,
    )
}

/// Shared by the selected tracks. Wall time and advertised media are distinct
/// from the availability offset used to start a low-latency request.
#[derive(Clone, Copy)]
pub(super) struct PeriodClock {
    live: bool,
    duration: Option<f64>,
    pub(super) elapsed: Option<f64>,
    depth: Option<f64>,
    has_successor: bool,
    published_successor: bool,
}

impl PeriodClock {
    /// Identify the latest Period that has started (not in the future by wall-clock)
    /// and published `<SegmentTimeline>` entries on all selected tracks.
    pub(super) fn last_published(
        mpd: &Mpd,
        now_unix_ms: i64,
        base_offset_secs: Option<f64>,
        preferred: Option<&str>,
    ) -> Option<usize> {
        if mpd.mpd_type != MpdType::Dynamic {
            return None;
        }
        mpd.periods.iter().enumerate().rposition(|(idx, period)| {
            period_elapsed_secs(mpd, idx, now_unix_ms, base_offset_secs)
                .is_none_or(|elapsed| elapsed >= 0.0)
                && select_representations_for(period, preferred).is_ok_and(|(primary, audio)| {
                    !primary.template.timeline.is_empty()
                        && audio.is_none_or(|a| !a.template.timeline.is_empty())
                })
        })
    }

    pub(super) fn new(
        mpd: &Mpd,
        idx: usize,
        now_ms: i64,
        base_offset_secs: Option<f64>,
        published: Option<usize>,
    ) -> Self {
        let live = mpd.mpd_type == MpdType::Dynamic;
        let elapsed = live
            .then(|| period_elapsed_secs(mpd, idx, now_ms, base_offset_secs))
            .flatten();
        Self {
            live,
            duration: period_bound_duration_secs(mpd, idx, base_offset_secs),
            elapsed,
            depth: mpd.time_shift_buffer_depth.and_then(|d| d.as_secs_f64()),
            has_successor: idx + 1 < mpd.periods.len(),
            published_successor: published.is_some_and(|last| last > idx),
        }
    }

    fn closed(self) -> bool {
        !self.live
            || match (self.elapsed, self.duration) {
                (Some(now), Some(end)) => now >= end,
                (_, None) | (None, Some(_)) => self.published_successor,
            }
    }
}

const TWO_POW_64_F64: f64 = 18_446_744_073_709_551_616.0;

fn checked_secs_to_ticks_floor(secs: f64, timescale: u64) -> DashClientResult<u64> {
    if !secs.is_finite() || secs <= 0.0 {
        return Ok(0);
    }
    let prod = (secs * (timescale as f64)).floor();
    if !prod.is_finite() || prod >= TWO_POW_64_F64 {
        return Err(DashClientError::InvalidManifest(
            ManifestError::TickOverflow,
        ));
    }
    Ok(prod as u64)
}

fn checked_secs_to_ticks_ceil(secs: f64, timescale: u64) -> DashClientResult<u64> {
    if !secs.is_finite() || secs <= 0.0 {
        return Ok(0);
    }
    let prod = (secs * (timescale as f64)).ceil();
    if !prod.is_finite() || prod >= TWO_POW_64_F64 {
        return Err(DashClientError::InvalidManifest(
            ManifestError::TickOverflow,
        ));
    }
    Ok(prod as u64)
}

fn checked_secs_to_ticks_round(secs: f64, timescale: u64) -> DashClientResult<u64> {
    if !secs.is_finite() || secs <= 0.0 {
        return Ok(0);
    }
    let prod = (secs * (timescale as f64)).round();
    if !prod.is_finite() || prod >= TWO_POW_64_F64 {
        return Err(DashClientError::InvalidManifest(
            ManifestError::TickOverflow,
        ));
    }
    Ok(prod as u64)
}

pub(super) fn consume_expansion_budget(
    remaining_budget: &mut usize,
    count: u64,
) -> DashClientResult<usize> {
    let count_usize =
        usize::try_from(count).map_err(|_| DashClientError::ManifestBudgetExceeded {
            limit: MAX_MANIFEST_EXPANDED_SEGMENTS,
        })?;
    *remaining_budget = remaining_budget.checked_sub(count_usize).ok_or(
        DashClientError::ManifestBudgetExceeded {
            limit: MAX_MANIFEST_EXPANDED_SEGMENTS,
        },
    )?;
    Ok(count_usize)
}

#[derive(Clone, Copy)]
struct TimelineEvalContext {
    is_live: bool,
    later_period_started: bool,
    period_end: Option<u64>,
    live_end: Option<u64>,
}

fn resolve_timeline_run(
    tpl: &SegmentTemplate,
    idx: usize,
    t0: u64,
    ctx: TimelineEvalContext,
) -> DashClientResult<(u64, u64)> {
    let entry = &tpl.timeline[idx];
    // Selection rejects pattern references before expansion. Only explicit,
    // positive durations can participate in the two arithmetic passes below.
    let d = entry
        .d
        .filter(|&d| d != 0)
        .ok_or(DashClientError::InvalidManifest(
            ManifestError::ZeroEntryDuration,
        ))?;
    let count = match entry.r {
        None | Some(0) => Ok(1),
        Some(r) if r > 0 => (r as u64)
            .checked_add(1)
            .ok_or(DashClientError::InvalidManifest(
                ManifestError::RepeatOverflow,
            )),
        Some(_) => {
            // ISO/IEC 23009-1 §5.3.9.6.1: negative `@r` (typically `r="-1"`) repeats `d`
            // up to the next `<S t="...">` start time, Period end, or current live edge.
            let next_t = tpl.timeline.get(idx + 1).and_then(|n| n.t);
            let mut closed_tail = false;
            let end_ticks = if let Some(nt) = next_t {
                if nt < t0 {
                    return Err(DashClientError::InvalidManifest(
                        ManifestError::DecreasingStart,
                    ));
                }
                Some(nt)
            } else if !ctx.is_live {
                closed_tail = ctx.period_end.is_some();
                match ctx.period_end {
                    Some(pe) => Some(pe),
                    None => Some(t0.checked_add(d).ok_or(DashClientError::InvalidManifest(
                        ManifestError::EntryEndOverflow,
                    ))?),
                }
            } else if let Some(le) = ctx.live_end {
                closed_tail = ctx.period_end.is_some_and(|pe| le >= pe);
                Some(ctx.period_end.map_or(le, |pe| pe.min(le)))
            } else if ctx.later_period_started
                && let Some(pe) = ctx.period_end
            {
                closed_tail = true;
                Some(pe)
            } else {
                Some(t0.checked_add(d).ok_or(DashClientError::InvalidManifest(
                    ManifestError::EntryEndOverflow,
                ))?)
            };
            Ok(match end_ticks {
                Some(end_t) if closed_tail && end_t > t0 => (end_t - t0).div_ceil(d),
                Some(end_t) if end_t > t0 => (end_t - t0) / d,
                _ => 0,
            })
        }
    }?;
    Ok((count, d))
}

/// Availability is a moving window. A published or inferable tail survives
/// clipping and deferral of the active CTE segment until Period settlement.
#[derive(Default)]
pub(super) struct SegmentWindow {
    pub(super) available: Vec<ExpandedSegment>,
    pub(super) declared_through: Option<u64>,
    pub(super) covers_period: bool,
    pub(super) period_closed: bool,
    pub(super) extent: Option<TrackExtent>,
}

pub(super) fn expand_available_segments(
    clock: PeriodClock,
    source: &Selection<'_>,
    period_origin: PeriodOrigin,
    ll_cte: bool,
    previous: Option<&TrackSchedule>,
    last_consumed: Option<u64>,
    remaining_budget: &mut usize,
) -> DashClientResult<SegmentWindow> {
    let tpl = &source.template;
    if tpl.timescale == 0 {
        return Err(DashClientError::InvalidManifest(
            ManifestError::ZeroTimescale,
        ));
    }
    let prior = previous.and_then(|track| track.extent);
    let is_live = clock.live;
    let timescale = tpl.timescale;
    let timescale_f = timescale as f64;
    let pto = tpl.presentation_time_offset.unwrap_or(0);
    let period_dur = clock.duration;
    let elapsed = clock.elapsed;
    let pre_period_start = is_live && elapsed.is_some_and(|e| e < 0.0);
    let period_closed = clock.closed();
    let live_elapsed = elapsed.map(|now| {
        if ll_cte {
            now + tpl.availability_time_offset.unwrap_or(0.0).max(0.0)
        } else {
            now
        }
    });

    if !tpl.timeline.is_empty() {
        let first_t0 = tpl.timeline[0].t.unwrap_or(pto);
        let dur_ticks = period_dur
            .map(|dur| checked_secs_to_ticks_round(dur, timescale))
            .transpose()?;
        let el_ticks = live_elapsed
            .map(|el| checked_secs_to_ticks_floor(el, timescale))
            .transpose()?;
        // Resolve an unanchored media clock at the Period level and retain/scale
        // it across refreshes and Representation switches within the Period.
        let base_t = prior
            .and_then(|extent| extent.origin(tpl))
            .unwrap_or_else(|| period_origin.origin_for(tpl));
        let period_end = dur_ticks
            .map(|ticks| {
                base_t
                    .checked_add(ticks)
                    .ok_or(DashClientError::InvalidManifest(
                        ManifestError::PeriodDurationOverflow,
                    ))
            })
            .transpose()?;
        let live_end = el_ticks
            .map(|ticks| {
                base_t
                    .checked_add(ticks)
                    .ok_or(DashClientError::InvalidManifest(
                        ManifestError::ElapsedOverflow,
                    ))
            })
            .transpose()?;
        let eval_ctx = TimelineEvalContext {
            is_live,
            later_period_started: clock.published_successor,
            period_end,
            live_end,
        };

        // Pass 1: O(timeline.len()), zero heap allocations — validate checked arithmetic across
        // every `<S>` entry and compute the exact timeline end tick for dynamic window clipping.
        let mut scan_num = tpl.start_number;
        let mut scan_cur_t: Option<u64> = None;
        let mut timeline_end_ticks = first_t0;
        for (idx, entry) in tpl.timeline.iter().enumerate() {
            let t0 = entry.t.or(scan_cur_t).unwrap_or(pto);
            let (count, d) = resolve_timeline_run(tpl, idx, t0, eval_ctx)?;
            if count == 0 {
                scan_cur_t = Some(t0);
                timeline_end_ticks = timeline_end_ticks.max(t0);
                continue;
            }
            let span = count
                .checked_mul(d)
                .ok_or(DashClientError::InvalidManifest(
                    ManifestError::TimelineDurationOverflow,
                ))?;
            let next_cur_t = t0
                .checked_add(span)
                .ok_or(DashClientError::InvalidManifest(
                    ManifestError::TimelineTimestampOverflow,
                ))?;
            scan_num = scan_num
                .checked_add(count)
                .ok_or(DashClientError::InvalidManifest(
                    ManifestError::TimelineNumberOverflow,
                ))?;
            scan_cur_t = Some(next_cur_t);
            timeline_end_ticks = timeline_end_ticks.max(next_cur_t);
        }

        if pre_period_start {
            return Ok(SegmentWindow {
                extent: prior,
                ..Default::default()
            });
        }

        let open = tpl
            .timeline
            .last()
            .is_some_and(|s| s.r.is_some_and(|r| r < 0));
        // A successor can be published before the final short segment appears.
        // Its publication does not increase the rounding error of this track.
        let extent = TrackExtent::timeline(
            tpl,
            base_t,
            timeline_end_ticks,
            scan_num,
            boundary::frame_ticks(source),
        );
        let published = (scan_num > tpl.start_number).then(|| scan_num - 1);
        let settled = period_dur
            .map(|seconds| extent.settled_through(seconds))
            .transpose()?
            .flatten();
        let covers_period = settled.is_none_or(|end| published.is_some_and(|last| last >= end));
        // Finite S entries only declare what is published. An open repeat also
        // declares the exact number of segments up to a known Period end.
        let declared_through = if open {
            published.max(settled)
        } else {
            published
        };
        let period_closed = if open && period_dur.is_none() && elapsed.is_some() {
            false
        } else {
            period_closed
                || (!open && clock.published_successor && period_dur.is_none())
                || (elapsed.is_none()
                    && clock.has_successor
                    && period_dur.is_some()
                    && !open
                    && covers_period)
        };
        let window_start_ticks = if is_live {
            if let Some(tsbd) = clock.depth {
                let tsbd_ticks = checked_secs_to_ticks_ceil(tsbd, timescale)?;
                let mut edge = timeline_end_ticks;
                if let (Some(elapsed), Some(el_ticks)) = (live_elapsed, el_ticks)
                    && period_dur.is_some_and(|d| elapsed >= d)
                {
                    edge = edge.max(base_t.saturating_add(el_ticks));
                }
                Some(edge.saturating_sub(tsbd_ticks))
            } else {
                None
            }
        } else {
            None
        };

        // Pass 2: mathematically clip every `<S>` entry to the active dynamic window in O(1)
        // before charging `remaining_budget` or allocating/iterating segments.
        let mut out = Vec::new();
        let mut num = tpl.start_number;
        let mut cur_t: Option<u64> = None;
        for (idx, entry) in tpl.timeline.iter().enumerate() {
            let t0 = entry.t.or(cur_t).unwrap_or(pto);
            let (count, d) = resolve_timeline_run(tpl, idx, t0, eval_ctx)?;
            if count == 0 {
                cur_t = Some(t0);
                continue;
            }
            let next_cur_t = t0 + count * d;
            let next_num = num + count;

            let first_i = match window_start_ticks {
                Some(ws) if ws > t0 => {
                    if next_cur_t <= ws {
                        count
                    } else {
                        ((ws - t0) / d).min(count)
                    }
                }
                _ => 0,
            };

            let emit_count = count - first_i;
            if emit_count > 0 {
                let reserve_n = consume_expansion_budget(remaining_budget, emit_count)?;
                out.reserve(reserve_n);
                let is_open_tail = entry.r.is_some_and(|r| r < 0) && idx + 1 == tpl.timeline.len();
                for i in first_i..count {
                    let raw_time = t0 + i * d;
                    let mut raw_end = raw_time + d;
                    if is_open_tail
                        && let Some(pe) = period_end
                        && pe > raw_time
                    {
                        raw_end = raw_end.min(pe);
                    }
                    let start_ticks = raw_time.saturating_sub(base_t);
                    let end_ticks = raw_end
                        .saturating_sub(base_t)
                        .max(start_ticks.saturating_add(1));
                    out.push(ExpandedSegment {
                        number: num + i,
                        raw_time,
                        interval: MediaInterval {
                            start_ticks,
                            end_ticks,
                            timescale,
                        },
                    });
                }
            }
            num = next_num;
            cur_t = Some(next_cur_t);
        }
        return Ok(SegmentWindow {
            available: out,
            declared_through,
            covers_period,
            period_closed,
            extent: Some(extent),
        });
    }

    if tpl.duration == Some(0) {
        return Err(DashClientError::InvalidManifest(
            ManifestError::ZeroDuration,
        ));
    }
    let Some(dur) = tpl.duration else {
        // ISO/IEC 23009-1 §5.3.9.5.3 defines one media segment here.
        // A static nonempty Period cannot use the live empty-window path.
        if !is_live && period_dur != Some(0.0) {
            return Err(DashClientError::UnsupportedSingleSegment);
        }
        let pruned_after_play =
            !pre_period_start && period_closed && previous.is_some_and(|t| t.initial_sync_done);
        return Ok(SegmentWindow {
            covers_period: pruned_after_play,
            period_closed: pruned_after_play,
            extent: prior,
            ..Default::default()
        });
    };
    if pre_period_start {
        return Ok(SegmentWindow {
            extent: prior,
            ..Default::default()
        });
    }
    let seg_dur_secs = (dur as f64) / timescale_f;

    let extent = TrackExtent::fixed(tpl, dur);
    let mut window = SegmentWindow {
        covers_period: true,
        period_closed,
        declared_through: period_dur
            .map(|seconds| extent.settled_through(seconds))
            .transpose()?
            .flatten(),
        extent: Some(extent),
        ..Default::default()
    };
    if is_live && (live_elapsed.is_some() || !period_closed) {
        if let Some(elapsed) = live_elapsed {
            let complete = period_dur.is_some_and(|end| elapsed >= end);
            if elapsed < seg_dur_secs && !complete {
                return Ok(window);
            }
            let elapsed_ticks = checked_secs_to_ticks_floor(elapsed, timescale)?;
            let mut avail_count = elapsed_ticks / dur;
            if let Some(p_dur) = period_dur {
                let period_ticks = checked_secs_to_ticks_ceil(p_dur, timescale)?;
                let max_period_count = period_ticks.div_ceil(dur).max(1);
                // The final segment may be shortened at a Period boundary.
                avail_count = if complete {
                    max_period_count
                } else {
                    avail_count.min(max_period_count)
                };
            }
            if avail_count == 0 {
                return Ok(window);
            }
            let latest_k = avail_count - 1;
            let tsbd_first_k = if let Some(tsbd) = clock.depth {
                let min_elapsed = (elapsed - tsbd).max(0.0);
                let min_ticks = checked_secs_to_ticks_floor(min_elapsed, timescale)?;
                min_ticks / dur
            } else {
                latest_k.saturating_sub(MAX_DYNAMIC_WINDOW_SEGMENTS - 1)
            };
            let consumed_first_k = last_consumed
                .filter(|&last| last >= tpl.start_number)
                .map(|last| (last - tpl.start_number).min(latest_k))
                .unwrap_or(0);
            let first_k = tsbd_first_k.max(consumed_first_k);
            if first_k > latest_k {
                return Ok(window);
            }

            let _ =
                tpl.start_number
                    .checked_add(latest_k)
                    .ok_or(DashClientError::InvalidManifest(
                        ManifestError::TemplateNumberOverflow,
                    ))?;
            let last_span = latest_k
                .checked_mul(dur)
                .ok_or(DashClientError::InvalidManifest(
                    ManifestError::TemplateTimestampOverflow,
                ))?;
            let _ = pto
                .checked_add(last_span)
                .ok_or(DashClientError::InvalidManifest(
                    ManifestError::TemplateTimestampOverflow,
                ))?;

            let emit_count = latest_k - first_k + 1;
            let cap = consume_expansion_budget(remaining_budget, emit_count)?;
            let period_ticks_opt = period_dur
                .map(|p_dur| checked_secs_to_ticks_ceil(p_dur, timescale))
                .transpose()?;
            let mut out = Vec::with_capacity(cap);
            for k in first_k..=latest_k {
                let raw_time = pto + k * dur;
                let start_ticks = k * dur;
                let mut end_ticks = start_ticks.saturating_add(dur);
                if let Some(pt) = period_ticks_opt
                    && pt > start_ticks
                {
                    end_ticks = end_ticks.min(pt);
                }
                out.push(ExpandedSegment {
                    number: tpl.start_number + k,
                    raw_time,
                    interval: MediaInterval {
                        start_ticks,
                        end_ticks,
                        timescale,
                    },
                });
            }
            window.available = out;
            return Ok(window);
        }
        let _ = consume_expansion_budget(remaining_budget, 1)?;
        window.available.push(ExpandedSegment {
            number: tpl.start_number,
            raw_time: pto,
            interval: MediaInterval {
                start_ticks: 0,
                end_ticks: dur,
                timescale,
            },
        });
        return Ok(window);
    }

    let Some(total_secs) = period_dur else {
        let _ = consume_expansion_budget(remaining_budget, 1)?;
        window.available.push(ExpandedSegment {
            number: tpl.start_number,
            raw_time: pto,
            interval: MediaInterval {
                start_ticks: 0,
                end_ticks: dur,
                timescale,
            },
        });
        return Ok(window);
    };
    let total_ticks = checked_secs_to_ticks_ceil(total_secs, timescale)?;
    let count = total_ticks.div_ceil(dur).max(1);
    let _ = tpl
        .start_number
        .checked_add(count)
        .ok_or(DashClientError::InvalidManifest(
            ManifestError::TemplateNumberOverflow,
        ))?;
    let total_span = count
        .checked_mul(dur)
        .ok_or(DashClientError::InvalidManifest(
            ManifestError::TemplateDurationOverflow,
        ))?;
    let _ = pto
        .checked_add(total_span)
        .ok_or(DashClientError::InvalidManifest(
            ManifestError::TemplateTimestampOverflow,
        ))?;

    let cap = consume_expansion_budget(remaining_budget, count)?;
    let mut out = Vec::with_capacity(cap);
    for i in 0..count {
        let raw_time = pto + i * dur;
        let start_ticks = i * dur;
        let mut end_ticks = start_ticks.saturating_add(dur);
        if total_ticks > start_ticks {
            end_ticks = end_ticks.min(total_ticks);
        }
        out.push(ExpandedSegment {
            number: tpl.start_number + i,
            raw_time,
            interval: MediaInterval {
                start_ticks,
                end_ticks,
                timescale,
            },
        });
    }
    window.available = out;
    Ok(window)
}
