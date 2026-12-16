//! Bound fixed-duration and SegmentTimeline expansion before allocating requests.
use chrono::DateTime;
use dash_formats::{
    mpd::Mpd,
    types::{MpdType, Period, SegmentTemplate},
};

use super::{MAX_DYNAMIC_WINDOW_SEGMENTS, MAX_MANIFEST_EXPANDED_SEGMENTS};
use crate::errors::{DashClientError, DashClientResult};

pub(super) fn effective_period_start_secs(mpd: &Mpd, period_idx: usize) -> f64 {
    let mut acc = 0.0f64;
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

pub(super) fn period_bound_duration_secs(mpd: &Mpd, period_idx: usize) -> Option<f64> {
    let period = mpd.periods.get(period_idx)?;
    if let Some(dur) = period.duration {
        return Some(dur.as_secs_f64());
    }
    let start_secs = effective_period_start_secs(mpd, period_idx);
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

pub(super) fn period_elapsed_secs(mpd: &Mpd, period_idx: usize, now_unix_ms: i64) -> Option<f64> {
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
    let period_start = effective_period_start_secs(mpd, period_idx);
    Some(ref_ms.saturating_sub(ast_ms) as f64 / 1000.0 - period_start)
}

const SUBFRAME_BOUNDARY_TOLERANCE_SECS: f64 = 0.05;

pub(super) fn period_has_published_timeline(period: &Period) -> bool {
    period.adaptation_sets.iter().any(|aset| {
        aset.segment_template
            .as_ref()
            .is_some_and(|tpl| !tpl.timeline.is_empty())
            || aset.representations.iter().any(|rep| {
                rep.segment_template
                    .as_ref()
                    .is_some_and(|tpl| !tpl.timeline.is_empty())
            })
    })
}

pub(super) fn later_period_has_published_timeline(mpd: &Mpd, period_idx: usize) -> bool {
    mpd.periods
        .get(period_idx.saturating_add(1)..)
        .is_some_and(|rest| rest.iter().any(period_has_published_timeline))
}

fn template_timeline_covers_bound(
    tpl: &SegmentTemplate,
    duration_secs: f64,
    later_period_started: bool,
) -> bool {
    if tpl.timeline.is_empty() || tpl.timescale == 0 {
        return false;
    }
    let Some(last) = tpl.timeline.last() else {
        return false;
    };
    if last.r.is_some_and(|r| r < 0) {
        return later_period_started;
    }
    let Ok(dur_ticks) = checked_secs_to_ticks_round(duration_secs, tpl.timescale) else {
        return false;
    };
    let pto = tpl.presentation_time_offset.unwrap_or(0);
    let first_t0 = tpl.timeline[0].t.unwrap_or(pto);
    let base_t = compute_timeline_base_t(pto, first_t0, Some(dur_ticks), None);
    let Some(period_end) = base_t.checked_add(dur_ticks) else {
        return false;
    };
    let eval_ctx = TimelineEvalContext {
        is_live: true,
        later_period_started,
        period_end: Some(period_end),
        live_end: None,
    };
    let mut cur_t: Option<u64> = None;
    let mut end_ticks = first_t0;
    for (idx, entry) in tpl.timeline.iter().enumerate() {
        let t0 = entry.t.or(cur_t).unwrap_or(pto);
        let Ok(count) = resolve_timeline_entry_count(tpl, idx, t0, eval_ctx) else {
            return false;
        };
        if count == 0 {
            cur_t = Some(t0);
            end_ticks = end_ticks.max(t0);
            continue;
        }
        let Some(span) = count.checked_mul(entry.d) else {
            return false;
        };
        let Some(next_t) = t0.checked_add(span) else {
            return false;
        };
        cur_t = Some(next_t);
        end_ticks = end_ticks.max(next_t);
    }
    timeline_end_covers_period(
        tpl,
        end_ticks,
        period_end,
        tpl.timescale as f64,
        later_period_started,
    )
}

fn period_explicit_timelines_cover_bound(
    period: &Period,
    duration_secs: f64,
    later_period_started: bool,
) -> bool {
    let mut saw_template = false;
    for aset in &period.adaptation_sets {
        for rep in &aset.representations {
            if let Some(tpl) = rep
                .segment_template
                .as_ref()
                .or(aset.segment_template.as_ref())
            {
                saw_template = true;
                if !template_timeline_covers_bound(tpl, duration_secs, later_period_started) {
                    return false;
                }
            }
        }
    }
    saw_template
}

fn period_uses_explicit_timeline(period: &Period) -> bool {
    let mut saw_template = false;
    for aset in &period.adaptation_sets {
        for rep in &aset.representations {
            if let Some(tpl) = rep
                .segment_template
                .as_ref()
                .or(aset.segment_template.as_ref())
            {
                saw_template = true;
                if tpl.timeline.is_empty() {
                    return false;
                }
            }
        }
    }
    saw_template
}

/// Availability offsets permit early requests, never an early Period change.
pub(super) fn period_closed(mpd: &Mpd, period_idx: usize, now_unix_ms: i64) -> bool {
    if mpd.mpd_type != MpdType::Dynamic {
        return true;
    }
    if let Some(elapsed) = period_elapsed_secs(mpd, period_idx, now_unix_ms) {
        return period_bound_duration_secs(mpd, period_idx)
            .is_some_and(|duration| elapsed >= duration);
    }
    if period_idx + 1 >= mpd.periods.len() {
        return false;
    }
    let Some(period) = mpd.periods.get(period_idx) else {
        return false;
    };
    if !period_uses_explicit_timeline(period) {
        return false;
    }
    let later_started = later_period_has_published_timeline(mpd, period_idx);
    if let Some(duration) = period_bound_duration_secs(mpd, period_idx) {
        period_explicit_timelines_cover_bound(period, duration, later_started) || later_started
    } else {
        later_started
    }
}

pub(super) fn implied_fixed_duration_last_number(
    tpl: &SegmentTemplate,
    implied_duration_secs: f64,
) -> DashClientResult<Option<u64>> {
    if !tpl.timeline.is_empty() || tpl.timescale == 0 || implied_duration_secs <= 0.0 {
        return Ok(None);
    }
    let Some(dur) = tpl.duration.filter(|&d| d > 0) else {
        return Ok(None);
    };
    let count = checked_secs_to_ticks_ceil(implied_duration_secs, tpl.timescale)?
        .div_ceil(dur)
        .max(1);
    let last = tpl
        .start_number
        .checked_add(count - 1)
        .ok_or(DashClientError::InvalidManifest(
            "Period segment number overflow",
        ))?;
    Ok(Some(last))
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

fn compute_timeline_base_t(
    pto: u64,
    first_t0: u64,
    dur_ticks: Option<u64>,
    el_ticks: Option<u64>,
) -> u64 {
    match dur_ticks.or(el_ticks) {
        Some(span)
            if pto
                .checked_add(span)
                .is_some_and(|pto_end| first_t0 <= pto_end) =>
        {
            pto
        }
        Some(_) => first_t0,
        None => pto,
    }
}

fn timeline_end_covers_period(
    tpl: &SegmentTemplate,
    timeline_end_ticks: u64,
    period_end: u64,
    timescale_f: f64,
    later_period_started: bool,
) -> bool {
    if timeline_end_ticks >= period_end {
        return true;
    }
    let Some(last) = tpl.timeline.last() else {
        return false;
    };
    if last.r.is_some_and(|r| r < 0) {
        return false;
    }
    let rem_ticks = period_end - timeline_end_ticks;
    if rem_ticks >= last.d {
        return false;
    }
    let rem_secs = (rem_ticks as f64) / timescale_f;
    rem_secs <= SUBFRAME_BOUNDARY_TOLERANCE_SECS || later_period_started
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
}

pub(super) fn expand_available_segments(
    mpd: &Mpd,
    period_idx: usize,
    tpl: &SegmentTemplate,
    ll_cte: bool,
    last_consumed: Option<u64>,
    now_unix_ms: i64,
    remaining_budget: &mut usize,
) -> DashClientResult<SegmentWindow> {
    if tpl.timescale == 0 {
        return Err(DashClientError::InvalidManifest(
            "<SegmentTemplate> timescale must be non-zero",
        ));
    }
    let is_live = mpd.mpd_type == MpdType::Dynamic;
    let timescale = tpl.timescale;
    let timescale_f = timescale as f64;
    let pto = tpl.presentation_time_offset.unwrap_or(0);
    let period_dur = period_bound_duration_secs(mpd, period_idx);
    let live_elapsed = if is_live {
        let offset = if ll_cte {
            tpl.availability_time_offset.unwrap_or(0.0).max(0.0)
        } else {
            0.0
        };
        period_elapsed_secs(mpd, period_idx, now_unix_ms).map(|elapsed| elapsed + offset)
    } else {
        None
    };

    if !tpl.timeline.is_empty() {
        let first_t0 = tpl.timeline[0].t.unwrap_or(pto);
        let dur_ticks = period_dur
            .map(|dur| checked_secs_to_ticks_round(dur, timescale))
            .transpose()?;
        let el_ticks = live_elapsed
            .map(|el| checked_secs_to_ticks_floor(el, timescale))
            .transpose()?;
        let base_t = compute_timeline_base_t(pto, first_t0, dur_ticks, el_ticks);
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
        let later_period_started = is_live && later_period_has_published_timeline(mpd, period_idx);
        let eval_ctx = TimelineEvalContext {
            is_live,
            later_period_started,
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

        let covers_period = period_end.is_none_or(|end| {
            timeline_end_covers_period(
                tpl,
                timeline_end_ticks,
                end,
                timescale_f,
                later_period_started,
            )
        });
        let mut declared_through = (scan_num > tpl.start_number).then(|| scan_num - 1);
        // An open-ended S declares repeats up to the known Period end even
        // while only its current prefix is fetchable.
        if let Some(end) = period_end
            && end > timeline_end_ticks
            && let Some(last) = tpl.timeline.last()
            && last.r.is_some_and(|r| r < 0)
        {
            let missing = (end - timeline_end_ticks).div_ceil(last.d);
            declared_through = Some(scan_num.checked_add(missing - 1).ok_or(
                DashClientError::InvalidManifest("Period segment number overflow"),
            )?);
        }
        let window_start_ticks = if is_live {
            if let Some(tsbd) = mpd.time_shift_buffer_depth {
                let tsbd_ticks = checked_secs_to_ticks_ceil(tsbd.as_secs_f64(), timescale)?;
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
        });
    }

    if tpl.duration == Some(0) {
        return Err(DashClientError::InvalidManifest(
            "<SegmentTemplate> duration must be non-zero",
        ));
    }
    let Some(dur) = tpl.duration else {
        return Ok(SegmentWindow::default());
    };
    let seg_dur_secs = (dur as f64) / timescale_f;

    let mut window = SegmentWindow {
        covers_period: true,
        ..Default::default()
    };
    if let Some(duration) = period_dur {
        let count = checked_secs_to_ticks_ceil(duration, timescale)?
            .div_ceil(dur)
            .max(1);
        window.declared_through = Some(tpl.start_number.checked_add(count - 1).ok_or(
            DashClientError::InvalidManifest("Period segment number overflow"),
        )?);
    }
    if is_live && (live_elapsed.is_some() || !period_closed(mpd, period_idx, now_unix_ms)) {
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
            let tsbd_first_k = if let Some(tsbd) = mpd.time_shift_buffer_depth {
                let min_elapsed = (elapsed - tsbd.as_secs_f64()).max(0.0);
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
