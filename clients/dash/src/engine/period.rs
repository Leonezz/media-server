//! Match the active Period across MPD reloads and settle both tracks before reusing numbers.
use dash_formats::{
    mpd::Mpd,
    types::{MpdType, Period, SegmentTemplate},
};

use super::{
    DashPullEngine, TrackSchedule,
    selection::{Selection, select_representations_for, select_representations_with_audio_for},
    timeline::{self, TrackExtent},
};
use crate::errors::{DashClientError, DashClientResult};

/// Determine the window origin once. Preflight and scheduling must charge the
/// same segments, including on the first refresh after an entire Period exits.
#[derive(Clone, Copy)]
pub(super) struct PeriodRefresh {
    pub(super) index: usize,
    pub(super) offset_secs: Option<f64>,
    transition: Transition,
}

#[derive(Clone, Copy)]
enum Transition {
    First,
    Resume,
    Replace {
        active_duration: Option<f64>,
        period_delta_secs: Option<f64>,
        skipped_segments: u64,
        first_missing_number: Option<u64>,
        has_gap: bool,
    },
}

impl PeriodRefresh {
    pub(super) fn active_index(self) -> Option<usize> {
        matches!(self.transition, Transition::Resume).then_some(self.index)
    }

    pub(super) fn join(mut self, target: Option<usize>) -> Self {
        // Only the initial media join can override a retained, empty Period.
        if let Some(index) = target
            && index != self.index
        {
            self.index = index;
            if matches!(self.transition, Transition::Resume) {
                self.transition = Transition::Replace {
                    active_duration: None,
                    period_delta_secs: None,
                    skipped_segments: 0,
                    first_missing_number: None,
                    has_gap: false,
                };
            }
        }
        self
    }
}

impl DashPullEngine {
    pub(super) fn can_advance(&self, period_count: usize) -> bool {
        self.active_period_idx + 1 < period_count
            && (self.static_seen
                || (self.primary.schedule.period_complete
                    && self
                        .audio
                        .as_ref()
                        .is_none_or(|track| track.schedule.period_complete)))
            && !self.has_pending_retry()
    }

    pub(super) fn current_period(&self) -> PeriodRefresh {
        PeriodRefresh {
            index: self.active_period_idx,
            offset_secs: self.evicted_period_offset_secs,
            transition: Transition::Resume,
        }
    }

    pub(super) fn period_refresh(&self, mpd: &Mpd, now_unix_ms: i64) -> PeriodRefresh {
        let Some((_, previous, _)) = self.last_mpd.as_ref() else {
            return PeriodRefresh {
                index: 0,
                offset_secs: Some(0.0),
                transition: Transition::First,
            };
        };
        let shift = ast_shift_secs(previous, mpd);
        let old_idx = self.active_period_idx;
        let old_offset = self.evicted_period_offset_secs;
        let old_start = timeline::try_abs_period_start_secs(previous, old_idx, old_offset);
        let tsb_floor_ns = (mpd.mpd_type == MpdType::Dynamic)
            .then(|| {
                let elapsed = timeline::mpd_elapsed_since_ast_ns(mpd, now_unix_ms)?;
                let depth =
                    timeline::period_boundary_ns(mpd.time_shift_buffer_depth?.as_secs_f64()?);
                Some(elapsed.saturating_sub(depth))
            })
            .flatten();
        // Periods and segments both occupy half-open intervals. A Period
        // ending at the lower edge has no media left in the current window.
        let expired =
            |end: f64| tsb_floor_ns.is_some_and(|floor| timeline::period_boundary_ns(end) <= floor);

        // A durable ID identifies the Period even when the manifest drops its prefix.
        // For anonymous Periods only the active media, predecessors, and wall-clock
        // time-shift eviction window provide evidence.
        let offset_for = |index: usize| -> Option<f64> {
            let evicted = old_idx.saturating_sub(index);
            timeline::try_abs_period_start_secs(previous, evicted, old_offset)
                .map(|s| (s - shift).max(0.0))
        };
        let matched = if let Some(id) = &self.active_period_id {
            mpd.periods.iter().position(|p| p.id.as_ref() == Some(id))
        } else {
            let old = &previous.periods[old_idx];
            (0..mpd.periods.len().min(old_idx + 1)).rev().find(|&idx| {
                let candidate = &mpd.periods[idx];
                if candidate.id.is_some()
                    || old.base_url != candidate.base_url
                    || old
                        .duration
                        .is_some_and(|duration| candidate.duration != Some(duration))
                {
                    return false;
                }
                let cand_offset = offset_for(idx);
                let start = timeline::try_abs_period_start_secs(mpd, idx, cand_offset);
                match (start, old_start) {
                    (Some(cs), Some(os)) if (cs + shift - os).abs() > 1e-6 => return false,
                    (Some(_), None) | (None, Some(_)) => return false,
                    _ => {}
                }
                if tsb_floor_ns.is_some() {
                    for pred_idx in 0..idx {
                        if let (Some(p_start), Some(p_dur)) = (
                            timeline::try_abs_period_start_secs(mpd, pred_idx, cand_offset),
                            timeline::period_bound_duration_secs(mpd, pred_idx, cand_offset),
                        ) && expired(p_start + p_dur)
                        {
                            return false;
                        }
                    }
                }
                let evicted = old_idx - idx;
                previous.periods[evicted..old_idx]
                    .iter()
                    .zip(&mpd.periods[..idx])
                    .all(|(before, after)| {
                        same_predecessor(before, after, self.preferred_layer.as_deref(), false)
                    })
                    && self.same_active_tracks(old, candidate)
            })
        };
        if let Some(index) = matched {
            let new_offset = mpd
                .periods
                .first()
                .and_then(|p| p.start)
                .and_then(|s| s.as_secs_f64())
                .or_else(|| offset_for(index));
            return PeriodRefresh {
                index,
                offset_secs: new_offset,
                transition: Transition::Resume,
            };
        }

        // `old_idx` was evicted! Determine which (if any) successor `k > old_idx` in `previous`
        // corresponds to `mpd.periods[0]`, so we account for all intermediate evicted periods
        // `previous.periods[old_idx + 1 .. evicted_end_idx]` and any positive media gap.
        let preferred = self.preferred_layer.as_deref();
        let matched_k = mpd.periods.first().and_then(|first_new| {
            if let Some(ref id) = first_new.id {
                ((old_idx + 1)..previous.periods.len())
                    .find(|&k| previous.periods[k].id.as_ref() == Some(id))
            } else {
                let mpd0_start_old = first_new
                    .start
                    .and_then(|s| s.as_secs_f64())
                    .map(|s| s + shift);
                ((old_idx + 1)..previous.periods.len()).find(|&k| {
                    let prev_k = &previous.periods[k];
                    if prev_k.id.is_some() {
                        return false;
                    }
                    let prev_k_start = timeline::try_abs_period_start_secs(previous, k, old_offset);
                    if let (Some(pks), Some(ns)) = (prev_k_start, mpd0_start_old)
                        && (pks - ns).abs() > 1e-6
                    {
                        return false;
                    }
                    if let (Some(pks), Some(pkd)) = (
                        prev_k_start,
                        timeline::period_bound_duration_secs(previous, k, old_offset),
                    ) && expired(pks - shift + pkd)
                    {
                        return false;
                    }
                    same_predecessor(prev_k, first_new, preferred, true)
                })
            }
        });
        let evicted_end_idx = matched_k.unwrap_or(previous.periods.len());

        // Convert the successor's start to the old clock before settling a previously open Period
        // when no intermediate periods intervened.
        let active_duration = timeline::period_bound_duration_secs(previous, old_idx, old_offset)
            .or_else(|| {
                if evicted_end_idx == old_idx + 1 {
                    let os = old_start?;
                    let end = mpd.periods.first()?.start?.as_secs_f64()? + shift;
                    (end > os).then_some(end - os)
                } else {
                    None
                }
            });

        let mut skipped_segments = 0u64;
        let mut first_missing_number: Option<u64> = None;
        for k in (old_idx + 1)..evicted_end_idx {
            let (count, first_num) =
                count_skipped_period_segments(previous, k, old_offset, preferred);
            skipped_segments = skipped_segments.saturating_add(count);
            if first_missing_number.is_none() {
                first_missing_number = first_num;
            }
        }

        let last_evicted_idx = evicted_end_idx - 1;
        let evicted_end_in_old_clock = if last_evicted_idx == old_idx {
            old_start.zip(active_duration).map(|(s, d)| s + d)
        } else {
            timeline::try_abs_period_start_secs(previous, last_evicted_idx, old_offset)
                .zip(timeline::period_bound_duration_secs(
                    previous,
                    last_evicted_idx,
                    old_offset,
                ))
                .map(|(s, d)| s + d)
        };

        let mut has_gap = skipped_segments > 0;
        if let (Some(evicted_end), Some(first_new_start)) = (
            evicted_end_in_old_clock,
            mpd.periods.first().and_then(|p| p.start?.as_secs_f64()),
        ) {
            let mpd0_start_old_clock = first_new_start + shift;
            let gap_secs = mpd0_start_old_clock - evicted_end;
            if gap_secs > 1e-6 {
                has_gap = true;
                let seg_secs = mpd
                    .periods
                    .first()
                    .and_then(|p| select_representations_for(p, preferred).ok())
                    .map(|(pri, _)| estimate_period_seg_secs(&pri.template))
                    .unwrap_or(2.0);
                let tracks = 1u64 + u64::from(self.audio.is_some());
                let gap_segs = ((gap_secs / seg_secs).ceil() as u64)
                    .max(1)
                    .saturating_mul(tracks);
                skipped_segments = skipped_segments.saturating_add(gap_segs);
                if first_missing_number.is_none() {
                    let fallback = self
                        .primary
                        .schedule
                        .next_expected_number
                        .or_else(|| {
                            mpd.periods
                                .first()
                                .and_then(|p| select_representations_for(p, preferred).ok())
                                .map(|(pri, _)| pri.template.start_number)
                        })
                        .unwrap_or(1);
                    first_missing_number = Some(fallback);
                }
            }
        }

        let new_offset_secs = mpd
            .periods
            .first()
            .and_then(|p| p.start)
            .and_then(|s| s.as_secs_f64())
            .or_else(|| {
                matched_k.and_then(|k| {
                    timeline::try_abs_period_start_secs(previous, k, old_offset)
                        .map(|s| (s - shift).max(0.0))
                })
            })
            .or_else(|| evicted_end_in_old_clock.map(|end| (end - shift).max(0.0)));

        let evicted_span_secs = evicted_end_in_old_clock
            .zip(old_start)
            .map(|(end, old_s)| end - old_s)
            .filter(|&d| d > 0.0);
        let summed_evicted_secs = active_duration.map(|mut sum| {
            for k in (old_idx + 1)..evicted_end_idx {
                if let Some(d) = timeline::period_bound_duration_secs(previous, k, old_offset)
                    .filter(|&d| d > 0.0)
                {
                    sum += d;
                }
            }
            sum
        });
        let period_delta_secs = old_start
            .zip(mpd.periods.first().and_then(|p| p.start?.as_secs_f64()))
            .map(|(old_s, new_s)| new_s + shift - old_s)
            .filter(|&d| d > 0.0)
            .or(evicted_span_secs)
            .or(summed_evicted_secs);

        PeriodRefresh {
            index: 0,
            offset_secs: new_offset_secs,
            transition: Transition::Replace {
                active_duration,
                period_delta_secs,
                skipped_segments,
                first_missing_number,
                has_gap,
            },
        }
    }

    fn same_active_tracks(&self, previous: &Period, candidate: &Period) -> bool {
        let primary = &self.primary.schedule;
        let audio = self.audio.as_ref().map(|track| &track.schedule);
        let bound_primary = primary
            .representation
            .as_deref()
            .or(self.preferred_layer.as_deref());
        let bound_audio = audio.and_then(|track| track.representation.as_deref());
        let Ok((old, old_audio)) =
            select_representations_with_audio_for(previous, bound_primary, bound_audio)
        else {
            return false;
        };
        let Ok((new, new_audio)) =
            select_representations_with_audio_for(candidate, bound_primary, bound_audio)
        else {
            return false;
        };
        same_source(&old, &new, primary)
            && match (old_audio, new_audio) {
                (None, _) => true,
                (Some(ref old), Some(ref new)) => {
                    audio.is_none_or(|track| same_source(old, new, track))
                }
                // A disappearing audio track is settled by the track planner.
                (Some(_), None) => true,
            }
    }

    pub(super) fn apply_period_refresh(
        &mut self,
        mpd: &Mpd,
        refresh: PeriodRefresh,
    ) -> DashClientResult<()> {
        match refresh.transition {
            Transition::First | Transition::Resume => {
                self.active_period_idx = refresh.index;
                self.active_period_id = mpd.periods[refresh.index].id.clone();
            }
            Transition::Replace {
                active_duration,
                period_delta_secs,
                skipped_segments,
                first_missing_number,
                has_gap,
            } => self.settle_and_advance_period(
                mpd,
                refresh.index,
                active_duration,
                period_delta_secs,
                skipped_segments,
                first_missing_number,
                has_gap,
            )?,
        }
        self.evicted_period_offset_secs = refresh.offset_secs;
        Ok(())
    }

    pub(super) fn advance_to_period(
        &mut self,
        mpd: &Mpd,
        next_idx: usize,
        evicted_duration: Option<f64>,
    ) -> DashClientResult<()> {
        let period_delta_secs =
            timeline::try_abs_period_start_secs(mpd, next_idx, self.evicted_period_offset_secs)
                .zip(timeline::try_abs_period_start_secs(
                    mpd,
                    self.active_period_idx,
                    self.evicted_period_offset_secs,
                ))
                .map(|(next_s, cur_s)| next_s - cur_s)
                .filter(|&d| d > 0.0)
                .or(evicted_duration)
                .or_else(|| {
                    timeline::period_bound_duration_secs(
                        mpd,
                        self.active_period_idx,
                        self.evicted_period_offset_secs,
                    )
                });
        self.settle_and_advance_period(
            mpd,
            next_idx,
            evicted_duration,
            period_delta_secs,
            0,
            None,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn settle_and_advance_period(
        &mut self,
        mpd: &Mpd,
        next_idx: usize,
        evicted_duration: Option<f64>,
        period_delta_secs: Option<f64>,
        extra_skipped: u64,
        extra_missing_number: Option<u64>,
        extra_gap: bool,
    ) -> DashClientResult<()> {
        let primary = self
            .primary
            .schedule
            .pending_at_boundary(evicted_duration)?;
        let audio = match &self.audio {
            Some(track) => track.schedule.pending_at_boundary(evicted_duration)?,
            None => None,
        };
        let had_media = self.primary.schedule.initial_sync_done;
        let losses = [primary, audio].into_iter().flatten();
        if self.require_complete {
            if let Some((number, _)) = losses.clone().min() {
                return Err(DashClientError::MissingSegment { number });
            }
            if had_media && let Some(number) = extra_missing_number {
                return Err(DashClientError::MissingSegment { number });
            }
        }
        self.segments_skipped = losses.fold(self.segments_skipped, |n, (_, count)| {
            n.saturating_add(count)
        });
        if had_media && extra_skipped > 0 {
            self.segments_skipped = self.segments_skipped.saturating_add(extra_skipped);
        }
        let max_delivered = self.primary.schedule.progress.max_timestamp().max(
            self.audio
                .as_ref()
                .and_then(|a| a.schedule.progress.max_timestamp()),
        );
        let period_had_media = self.period_presentation_anchor_ns.is_some()
            || self.primary.schedule.has_delivered_period_media()
            || self
                .audio
                .as_ref()
                .is_some_and(|a| a.schedule.has_delivered_period_media())
            || self.primary.schedule.consumed_media_end.is_some()
            || self
                .audio
                .as_ref()
                .is_some_and(|a| a.schedule.consumed_media_end.is_some());
        if period_had_media {
            let current_origin_ns = self.period_presentation_anchor_ns.unwrap_or_else(|| {
                let tracks = || {
                    std::iter::once(&self.primary)
                        .chain(&self.audio)
                        .map(|track| &track.schedule)
                };
                let active_track = tracks()
                    .find(|s| s.extent.is_some() && s.has_delivered_period_media())
                    .or_else(|| {
                        tracks().find(|s| s.extent.is_some() && s.consumed_media_end.is_some())
                    })
                    .or_else(|| tracks().find(|s| s.extent.is_some()));
                active_track.map_or(0, |s| {
                    s.extent
                        .map_or(0, |e| e.self_origin().as_ns())
                        .saturating_add(s.timestamp_shift_ns)
                })
            });
            let consumed_ns = self
                .primary
                .schedule
                .consumed_media_end
                .map_or(0, |t| t.as_ns())
                .max(
                    self.audio
                        .as_ref()
                        .and_then(|a| a.schedule.consumed_media_end)
                        .map_or(0, |t| t.as_ns()),
                );
            let mpd_delta_ns = period_delta_secs
                .filter(|d| *d > 0.0)
                .map(timeline::period_boundary_ns)
                .unwrap_or(0);
            let mut next_anchor_ns =
                current_origin_ns.saturating_add(mpd_delta_ns.max(consumed_ns));
            if let Some(ts) = max_delivered {
                next_anchor_ns = next_anchor_ns.max(i128::from(ts).saturating_add(1));
            }
            self.period_presentation_anchor_ns = Some(next_anchor_ns);
        }
        self.period_generation = self.period_generation.wrapping_add(1);
        self.active_period_idx = next_idx;
        self.active_period_id = mpd.periods[next_idx].id.clone();
        self.join_anchor = None;
        let gap = had_media && extra_gap;
        self.primary.response_progress = None;
        self.primary.demux.reset_timeline();
        self.primary.schedule.reset_for_new_period(true);
        if let Some(track) = &mut self.audio {
            track.response_progress = None;
            track.demux.reset_timeline();
            track.schedule.reset_for_new_period(audio.is_some() || gap);
        }
        Ok(())
    }
}

impl TrackSchedule {
    fn pending_at_boundary(
        &self,
        evicted_duration: Option<f64>,
    ) -> DashClientResult<Option<(u64, u64)>> {
        let mut through = self.declared_through;
        if self.initial_sync_done
            && let (Some(duration), Some(extent)) = (evicted_duration, self.extent)
        {
            through = through.max(extent.settled_through(duration)?);
        }
        Ok(self.outstanding_through(through))
    }
}

fn ast_shift_secs(previous: &Mpd, next: &Mpd) -> f64 {
    let ast = |mpd: &Mpd| {
        mpd.availability_start_time
            .as_deref()
            .and_then(timeline::parse_rfc3339_ms)
    };
    match (ast(previous), ast(next)) {
        (Some(before), Some(after)) => (after - before) as f64 / 1000.0,
        _ => 0.0,
    }
}

fn same_source(old: &Selection<'_>, next: &Selection<'_>, track: &TrackSchedule) -> bool {
    same_template_header(old, next)
        && track
            .extent
            .filter(|_| track.initial_sync_done)
            .is_none_or(|extent| extent.can_continue_to(&old.template, &next.template))
}

fn same_predecessor(
    old: &Period,
    next: &Period,
    preferred: Option<&str>,
    allow_announced_to_publish: bool,
) -> bool {
    if old.id.is_some() || next.id.is_some() {
        return old.id == next.id;
    }
    if old.base_url != next.base_url
        || (allow_announced_to_publish
            && old.duration.is_some_and(|dur| next.duration != Some(dur)))
        || (!allow_announced_to_publish && old.duration != next.duration)
    {
        return false;
    }
    let (Ok((before, before_audio)), Ok((after, after_audio))) = (
        select_representations_for(old, preferred),
        select_representations_for(next, preferred),
    ) else {
        return false;
    };
    same_track(&before, &after, allow_announced_to_publish)
        && match (before_audio, after_audio) {
            (None, None) => true,
            (Some(ref ba), Some(ref aa)) => same_track(ba, aa, allow_announced_to_publish),
            (Some(_), None) | (None, Some(_)) => false,
        }
}

fn same_track(
    before: &Selection<'_>,
    after: &Selection<'_>,
    allow_announced_to_publish: bool,
) -> bool {
    if !same_template_header(before, after)
        || after.template.start_number < before.template.start_number
    {
        return false;
    }
    // A future Period can advertise an estimated duration before its first
    // timeline is published. No segment in this track has been consumed yet.
    if allow_announced_to_publish
        && before.template.timeline.is_empty()
        && !after.template.timeline.is_empty()
    {
        return true;
    }
    if before.template.duration != after.template.duration {
        return false;
    }
    match TrackExtent::from_template(&before.template) {
        Some(extent) => extent.can_continue_to(&before.template, &after.template),
        None => allow_announced_to_publish || after.template.timeline.is_empty(),
    }
}

fn same_template_header(old: &Selection<'_>, next: &Selection<'_>) -> bool {
    old.aset.base_url == next.aset.base_url
        && old.rep.base_url == next.rep.base_url
        && old.template.initialization == next.template.initialization
        && old.template.media == next.template.media
        && old.template.timescale == next.template.timescale
        && old.template.presentation_time_offset.unwrap_or(0)
            == next.template.presentation_time_offset.unwrap_or(0)
}

fn estimate_period_seg_secs(tpl: &SegmentTemplate) -> f64 {
    let ts = tpl.timescale.max(1) as f64;
    if let Some(dur) = tpl.duration.filter(|&d| d > 0) {
        return ((dur as f64) / ts).max(0.1);
    }
    if let Some(last) = tpl.timeline.last().filter(|e| e.d > 0) {
        return ((last.d as f64) / ts).max(0.1);
    }
    2.0
}

fn count_skipped_period_segments(
    mpd: &Mpd,
    period_idx: usize,
    base_offset: Option<f64>,
    preferred: Option<&str>,
) -> (u64, Option<u64>) {
    let Some(period) = mpd.periods.get(period_idx) else {
        return (0, None);
    };
    let p_dur = timeline::period_bound_duration_secs(mpd, period_idx, base_offset);
    let Ok((primary, audio)) = select_representations_for(period, preferred) else {
        return (0, None);
    };
    let mut total_skipped = 0u64;
    let mut first_missing: Option<u64> = None;
    for (track_idx, sel) in [Some(primary), audio].into_iter().flatten().enumerate() {
        let tpl = &sel.template;
        let ts = tpl.timescale.max(1) as f64;
        let count = if !tpl.timeline.is_empty() {
            let pto = tpl.presentation_time_offset.unwrap_or(0);
            let mut cur_t: Option<u64> = None;
            let mut segs = 0u64;
            for (i, entry) in tpl.timeline.iter().enumerate() {
                if entry.d == 0 {
                    continue;
                }
                let t0 = entry.t.or(cur_t).unwrap_or(pto);
                let c = match entry.r.unwrap_or(0) {
                    r if r >= 0 => (r as u64).saturating_add(1),
                    _ => match tpl.timeline.get(i + 1).and_then(|n| n.t) {
                        Some(nt) if nt >= t0 => (nt - t0) / entry.d,
                        _ => match p_dur {
                            Some(secs) if secs > 0.0 => {
                                let bound = pto.saturating_add((secs * ts).round() as u64);
                                if bound > t0 {
                                    (bound - t0).div_ceil(entry.d)
                                } else {
                                    1
                                }
                            }
                            _ => 1,
                        },
                    },
                };
                segs = segs.saturating_add(c);
                cur_t = Some(t0.saturating_add(c.saturating_mul(entry.d)));
            }
            segs
        } else if let Some(dur) = tpl.duration.filter(|&d| d > 0) {
            match p_dur {
                Some(secs) if secs <= 0.0 => 0,
                Some(secs) => ((secs * ts).ceil() as u64).div_ceil(dur).max(1),
                None => 1,
            }
        } else if p_dur == Some(0.0) {
            0
        } else {
            1
        };
        if count > 0 {
            total_skipped = total_skipped.saturating_add(count);
            if track_idx == 0 || first_missing.is_none() {
                first_missing = Some(tpl.start_number);
            }
        }
    }
    (total_skipped, first_missing)
}
