//! Bound fixed-duration and SegmentTimeline expansion before allocating requests.
use chrono::DateTime;
use dash_formats::{
    mpd::Mpd,
    types::{MpdType, SegmentTemplate},
};

use super::{
    MAX_DYNAMIC_WINDOW_SEGMENTS, MAX_MANIFEST_EXPANDED_SEGMENTS, TrackSchedule,
    selection::{Selection, select_representations_for},
};
use crate::errors::{DashClientError, DashClientResult};

mod boundary;
pub(super) use boundary::TrackExtent;

pub(super) fn abs_period_start_secs(mpd: &Mpd, period_idx: usize, base_offset_secs: f64) -> f64 {
    let mut acc = base_offset_secs;
    for (idx, p) in mpd.periods.iter().enumerate() {
        if let Some(start) = p.start {
            acc = start.as_secs_f64();
        }
        if idx == period_idx {
            return acc;
        }
        if let Some(dur) = p.duration {
            acc += dur.as_secs_f64();
        }
    }
    acc
}

pub(super) fn period_bound_duration_secs(
    mpd: &Mpd,
    period_idx: usize,
    base_offset_secs: f64,
) -> Option<f64> {
    let period = mpd.periods.get(period_idx)?;
    if let Some(dur) = period.duration {
        return Some(dur.as_secs_f64());
    }
    let start_secs = abs_period_start_secs(mpd, period_idx, base_offset_secs);
    if let Some(next_p) = mpd.periods.get(period_idx + 1)
        && let Some(next_start) = next_p.start
    {
        let diff = next_start.as_secs_f64() - start_secs;
        if diff > 0.0 {
            return Some(diff);
        }
    }
    if period_idx + 1 == mpd.periods.len()
        && let Some(total) = mpd.media_presentation_duration
    {
        let diff = total.as_secs_f64() - start_secs;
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

pub(super) fn period_elapsed_secs(
    mpd: &Mpd,
    period_idx: usize,
    now_unix_ms: i64,
    base_offset_secs: f64,
) -> Option<f64> {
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
    let period_start = abs_period_start_secs(mpd, period_idx, base_offset_secs);
    Some((ref_ms as f64 - ast_ms as f64) / 1000.0 - period_start)
}

fn track_has_published_at(tpl: &SegmentTemplate, elapsed_secs: f64) -> bool {
    let ts = tpl.timescale.max(1) as f64;
    if !tpl.timeline.is_empty() {
        if tpl.timeline.len() == 1 && tpl.timeline[0].r.is_some_and(|r| r < 0) {
            return elapsed_secs >= (tpl.timeline[0].d as f64) / ts;
        }
        return true;
    }
    tpl.duration
        .filter(|&d| d > 0)
        .is_some_and(|dur| elapsed_secs >= (dur as f64) / ts)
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
    /// Determine the publication frontier once for the whole MPD during preflight.
    pub(super) fn last_published(
        mpd: &Mpd,
        now_ms: i64,
        base_offset_secs: f64,
        preferred: Option<&str>,
    ) -> Option<usize> {
        if mpd.mpd_type != MpdType::Dynamic {
            return None;
        }
        let has_ast = mpd
            .availability_start_time
            .as_deref()
            .and_then(parse_rfc3339_ms)
            .is_some();
        if has_ast {
            return (0..mpd.periods.len()).rfind(|&idx| {
                let Some(el) = period_elapsed_secs(mpd, idx, now_ms, base_offset_secs) else {
                    return false;
                };
                if el < 0.0 {
                    return false;
                }
                select_representations_for(&mpd.periods[idx], preferred).is_ok_and(
                    |(primary, audio)| {
                        track_has_published_at(primary.template, el)
                            && audio.is_none_or(|a| track_has_published_at(a.template, el))
                    },
                )
            });
        }
        // Fixed-duration announcements and unused Representations do not prove
        // that the selected presentation has published its first segment.
        mpd.periods.iter().rposition(|period| {
            select_representations_for(period, preferred).is_ok_and(|(primary, audio)| {
                !primary.template.timeline.is_empty()
                    && audio.is_none_or(|a| {
                        !a.template.timeline.is_empty() || a.template.duration.is_some()
                    })
            })
        })
    }

    pub(super) fn new(
        mpd: &Mpd,
        idx: usize,
        now_ms: i64,
        base_offset_secs: f64,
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
            depth: mpd.time_shift_buffer_depth.map(|d| d.as_secs_f64()),
            has_successor: idx + 1 < mpd.periods.len(),
            published_successor: published.is_some_and(|last| last > idx),
        }
    }

    fn closed(self) -> bool {
        !self.live
            || self.elapsed.map_or(self.published_successor, |now| {
                self.duration.is_some_and(|end| now >= end)
            })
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
            "DASH segment timeline tick conversion overflow",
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
            "DASH segment timeline tick conversion overflow",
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
            "DASH segment timeline tick conversion overflow",
        ));
    }
    Ok(prod as u64)
}

fn consume_expansion_budget(remaining_budget: &mut usize, count: u64) -> DashClientResult<usize> {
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

fn compute_timeline_base_t(pto: u64, first_t0: u64, start_number: u64, first_d: u64) -> u64 {
    if first_t0 <= pto {
        return pto;
    }
    let prior_segments = start_number.saturating_sub(1);
    let Some(prior_span) = prior_segments.checked_mul(first_d) else {
        return pto;
    };
    let implied_origin = first_t0.saturating_sub(prior_span);
    if implied_origin.abs_diff(pto) <= first_d {
        pto
    } else {
        implied_origin
    }
}

#[derive(Clone, Copy)]
struct TimelineEvalContext {
    is_live: bool,
    later_period_started: bool,
    period_end: Option<u64>,
    live_end: Option<u64>,
}

fn resolve_timeline_entry_count(
    tpl: &SegmentTemplate,
    idx: usize,
    t0: u64,
    ctx: TimelineEvalContext,
) -> DashClientResult<u64> {
    let entry = &tpl.timeline[idx];
    if entry.d == 0 {
        return Err(DashClientError::InvalidManifest(
            "<SegmentTimeline> <S> entry has zero duration `d`",
        ));
    }
    match entry.r {
        None | Some(0) => Ok(1),
        Some(r) if r > 0 => (r as u64)
            .checked_add(1)
            .ok_or(DashClientError::InvalidManifest(
                "<SegmentTimeline> @r repeat count overflow",
            )),
        Some(_) => {
            // ISO/IEC 23009-1 §5.3.9.6.1: negative `@r` (typically `r="-1"`) repeats `d`
            // up to the next `<S t="...">` start time, Period end, or current live edge.
            let next_t = tpl.timeline.get(idx + 1).and_then(|n| n.t);
            let mut closed_tail = false;
            let end_ticks = if let Some(nt) = next_t {
                if nt < t0 {
                    return Err(DashClientError::InvalidManifest(
                        "<SegmentTimeline> negative @r followed by decreasing @t",
                    ));
                }
                Some(nt)
            } else if !ctx.is_live {
                closed_tail = ctx.period_end.is_some();
                match ctx.period_end {
                    Some(pe) => Some(pe),
                    None => Some(t0.checked_add(entry.d).ok_or(
                        DashClientError::InvalidManifest("<SegmentTimeline> @t + @d overflow"),
                    )?),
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
                Some(
                    t0.checked_add(entry.d)
                        .ok_or(DashClientError::InvalidManifest(
                            "<SegmentTimeline> @t + @d overflow",
                        ))?,
                )
            };
            Ok(match end_ticks {
                Some(end_t) if closed_tail && end_t > t0 => (end_t - t0).div_ceil(entry.d),
                Some(end_t) if end_t > t0 => (end_t - t0) / entry.d,
                _ => 0,
            })
        }
    }
}

/// Availability is a moving window. A published or inferable tail survives
/// clipping and deferral of the active CTE segment until Period settlement.
#[derive(Default)]
pub(super) struct SegmentWindow {
    pub(super) available: Vec<(u64, Option<u64>)>,
    pub(super) declared_through: Option<u64>,
    pub(super) covers_period: bool,
    pub(super) period_closed: bool,
    pub(super) extent: Option<TrackExtent>,
}

pub(super) fn expand_available_segments(
    clock: PeriodClock,
    source: Selection<'_>,
    ll_cte: bool,
    previous: Option<&TrackSchedule>,
    last_consumed: Option<u64>,
    remaining_budget: &mut usize,
) -> DashClientResult<SegmentWindow> {
    let tpl = source.template;
    if tpl.timescale == 0 {
        return Err(DashClientError::InvalidManifest(
            "<SegmentTemplate> timescale must be non-zero",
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
        // Resolve an unanchored media clock only once. Wall time and the first
        // visible S can both change during a single Period.
        let base_t = prior
            .and_then(|extent| extent.origin(tpl))
            .unwrap_or_else(|| {
                compute_timeline_base_t(pto, first_t0, tpl.start_number, tpl.timeline[0].d)
            });
        let period_end = dur_ticks
            .map(|ticks| {
                base_t
                    .checked_add(ticks)
                    .ok_or(DashClientError::InvalidManifest(
                        "<SegmentTimeline> Period duration ticks overflow",
                    ))
            })
            .transpose()?;
        let live_end = el_ticks
            .map(|ticks| {
                base_t
                    .checked_add(ticks)
                    .ok_or(DashClientError::InvalidManifest(
                        "<SegmentTimeline> live elapsed ticks overflow",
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
            let count = resolve_timeline_entry_count(tpl, idx, t0, eval_ctx)?;
            if count == 0 {
                scan_cur_t = Some(t0);
                timeline_end_ticks = timeline_end_ticks.max(t0);
                continue;
            }
            let span = count
                .checked_mul(entry.d)
                .ok_or(DashClientError::InvalidManifest(
                    "<SegmentTimeline> segment duration multiplication overflow",
                ))?;
            let next_cur_t = t0
                .checked_add(span)
                .ok_or(DashClientError::InvalidManifest(
                    "<SegmentTimeline> segment timestamp overflow",
                ))?;
            scan_num = scan_num
                .checked_add(count)
                .ok_or(DashClientError::InvalidManifest(
                    "<SegmentTimeline> segment number overflow",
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
        let base_ft = boundary::frame_ticks(source);
        let effective_ft = if clock.published_successor && !open {
            base_ft.max(boundary::min_timeline_d(tpl).map_or(0, |d| d / 2))
        } else {
            base_ft
        };
        let extent = TrackExtent::timeline(tpl, base_t, timeline_end_ticks, scan_num, effective_ft);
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
        let period_closed = period_closed
            || (elapsed.is_none()
                && clock.has_successor
                && period_dur.is_some()
                && !open
                && covers_period);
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
            let count = resolve_timeline_entry_count(tpl, idx, t0, eval_ctx)?;
            if count == 0 {
                cur_t = Some(t0);
                continue;
            }
            let next_cur_t = t0 + count * entry.d;
            let next_num = num + count;

            let first_i = match window_start_ticks {
                Some(ws) if ws > t0 => {
                    if next_cur_t <= ws {
                        count
                    } else {
                        ((ws - t0) / entry.d).min(count)
                    }
                }
                _ => 0,
            };

            let emit_count = count - first_i;
            if emit_count > 0 {
                let reserve_n = consume_expansion_budget(remaining_budget, emit_count)?;
                out.reserve(reserve_n);
                for i in first_i..count {
                    out.push((num + i, Some(t0 + i * entry.d)));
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
            "<SegmentTemplate> duration must be non-zero",
        ));
    }
    let Some(dur) = tpl.duration else {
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
                        "<SegmentTemplate> segment number overflow",
                    ))?;
            let last_span = latest_k
                .checked_mul(dur)
                .ok_or(DashClientError::InvalidManifest(
                    "<SegmentTemplate> segment timestamp overflow",
                ))?;
            let _ = pto
                .checked_add(last_span)
                .ok_or(DashClientError::InvalidManifest(
                    "<SegmentTemplate> segment timestamp overflow",
                ))?;

            let emit_count = latest_k - first_k + 1;
            let cap = consume_expansion_budget(remaining_budget, emit_count)?;
            let mut out = Vec::with_capacity(cap);
            for k in first_k..=latest_k {
                out.push((tpl.start_number + k, Some(pto + k * dur)));
            }
            window.available = out;
            return Ok(window);
        }
        let _ = consume_expansion_budget(remaining_budget, 1)?;
        window.available.push((tpl.start_number, Some(pto)));
        return Ok(window);
    }

    let Some(total_secs) = period_dur else {
        let _ = consume_expansion_budget(remaining_budget, 1)?;
        window.available.push((tpl.start_number, Some(pto)));
        return Ok(window);
    };
    let total_ticks = checked_secs_to_ticks_ceil(total_secs, timescale)?;
    let count = total_ticks.div_ceil(dur).max(1);
    let _ = tpl
        .start_number
        .checked_add(count)
        .ok_or(DashClientError::InvalidManifest(
            "<SegmentTemplate> segment number overflow",
        ))?;
    let total_span = count
        .checked_mul(dur)
        .ok_or(DashClientError::InvalidManifest(
            "<SegmentTemplate> segment duration overflow",
        ))?;
    let _ = pto
        .checked_add(total_span)
        .ok_or(DashClientError::InvalidManifest(
            "<SegmentTemplate> segment timestamp overflow",
        ))?;

    let cap = consume_expansion_budget(remaining_budget, count)?;
    let mut out = Vec::with_capacity(cap);
    for i in 0..count {
        out.push((tpl.start_number + i, Some(pto + i * dur)));
    }
    window.available = out;
    Ok(window)
}
