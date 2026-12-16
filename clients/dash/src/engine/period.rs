//! Match the active Period across MPD reloads and settle both tracks before reusing numbers.
use dash_formats::{
    mpd::Mpd,
    types::{Period, SegmentTemplate},
};

use super::{
    DashPullEngine, TrackSchedule, selection,
    timeline::{self, TrackExtent},
};
use crate::errors::{DashClientError, DashClientResult};

impl DashPullEngine {
    pub(super) fn can_advance(&self, mpd: &Mpd) -> bool {
        self.active_period_idx + 1 < mpd.periods.len()
            && (self.static_seen
                || (self.primary.schedule.period_complete
                    && self
                        .audio
                        .as_ref()
                        .is_none_or(|track| track.schedule.period_complete)))
            && !self.has_pending_retry()
    }

    pub(super) fn find_matching_period(
        &self,
        mpd: &Mpd,
        preferred: Option<&str>,
    ) -> Option<(usize, f64)> {
        let (_, previous, _) = self.last_mpd.as_ref()?;
        let ast_shift_secs = Self::ast_shift_secs(previous, mpd);
        if let Some(id) = &self.active_period_id {
            let idx = mpd.periods.iter().position(|p| p.id.as_ref() == Some(id))?;
            let evicted = self.active_period_idx.saturating_sub(idx);
            let new_offset = self.shifted_base_offset(previous, evicted, ast_shift_secs);
            return Some((idx, new_offset));
        }

        let old_idx = self.active_period_idx;
        let _old = previous.periods.get(old_idx)?;
        let active_primary_rep = self
            .primary
            .schedule
            .representation
            .as_deref()
            .or(preferred);
        let active_audio_rep = self
            .audio
            .as_ref()
            .and_then(|a| a.schedule.representation.as_deref());
        let primary_extent = self
            .primary
            .schedule
            .extent
            .filter(|_| self.primary.schedule.initial_sync_done);
        let audio_extent = self
            .audio
            .as_ref()
            .and_then(|a| a.schedule.extent.filter(|_| a.schedule.initial_sync_done));

        for evicted in 0..=old_idx {
            let candidate_idx = old_idx - evicted;
            if candidate_idx >= mpd.periods.len() {
                continue;
            }
            let new_offset = self.shifted_base_offset(previous, evicted, ast_shift_secs);
            let overlap_len = (previous.periods.len() - evicted).min(mpd.periods.len());
            let mut overlap_ok = true;

            for offset in 0..overlap_len {
                let prev_idx = evicted + offset;
                let prev_p = &previous.periods[prev_idx];
                let cand_p = &mpd.periods[offset];
                if prev_p.id != cand_p.id || prev_p.base_url != cand_p.base_url {
                    overlap_ok = false;
                    break;
                }
                if prev_p.id.is_some() {
                    continue;
                }
                let prev_start = timeline::abs_period_start_secs(
                    previous,
                    prev_idx,
                    self.evicted_period_offset_secs,
                );
                let cand_start = timeline::abs_period_start_secs(mpd, offset, new_offset);
                let same_start = (cand_start - prev_start).abs() <= 1e-6;
                if !same_start && (prev_p.start.is_some() || cand_p.start.is_some()) {
                    overlap_ok = false;
                    break;
                }
                if let Some(before) = prev_p.duration
                    && cand_p.duration != Some(before)
                {
                    overlap_ok = false;
                    break;
                }

                if prev_idx == old_idx {
                    if selection::select_representations_for(cand_p, preferred).is_err() {
                        overlap_ok = false;
                        break;
                    }
                    let implicit = prev_p.start.is_none() && cand_p.start.is_none();
                    let consumed = self
                        .primary
                        .schedule
                        .last_consumed_number
                        .filter(|_| implicit);
                    let audio_consumed = self
                        .audio
                        .as_ref()
                        .and_then(|a| a.schedule.last_consumed_number.filter(|_| implicit));
                    if !same_active_tracks(
                        prev_p,
                        cand_p,
                        active_primary_rep,
                        active_audio_rep,
                        primary_extent,
                        audio_extent,
                        consumed,
                        audio_consumed,
                    ) {
                        overlap_ok = false;
                        break;
                    }
                } else if !same_passive_tracks(prev_p, cand_p, preferred) {
                    overlap_ok = false;
                    break;
                }
            }

            if overlap_ok {
                return Some((candidate_idx, new_offset));
            }
        }
        None
    }

    fn ast_shift_secs(previous: &Mpd, next: &Mpd) -> f64 {
        match (
            previous
                .availability_start_time
                .as_deref()
                .and_then(timeline::parse_rfc3339_ms),
            next.availability_start_time
                .as_deref()
                .and_then(timeline::parse_rfc3339_ms),
        ) {
            (Some(old_ast), Some(new_ast)) if new_ast > old_ast => {
                (new_ast - old_ast) as f64 / 1000.0
            }
            _ => 0.0,
        }
    }

    fn shifted_base_offset(
        &self,
        previous: &Mpd,
        evicted_count: usize,
        ast_shift_secs: f64,
    ) -> f64 {
        let raw = if evicted_count == 0 || previous.periods.is_empty() {
            self.evicted_period_offset_secs
        } else if evicted_count < previous.periods.len() {
            timeline::abs_period_start_secs(
                previous,
                evicted_count,
                self.evicted_period_offset_secs,
            )
        } else {
            let last_idx = previous.periods.len() - 1;
            let last_start = timeline::abs_period_start_secs(
                previous,
                last_idx,
                self.evicted_period_offset_secs,
            );
            let last_dur = timeline::period_bound_duration_secs(
                previous,
                last_idx,
                self.evicted_period_offset_secs,
            )
            .unwrap_or(0.0);
            last_start + last_dur
        };
        (raw - ast_shift_secs).max(0.0)
    }

    pub(super) fn sync_active_period(
        &mut self,
        mpd: &Mpd,
        join: Option<usize>,
    ) -> DashClientResult<()> {
        let next_idx = join.unwrap_or(0);
        let next = mpd
            .periods
            .get(next_idx)
            .ok_or(DashClientError::EmptyManifest)?;
        let Some((_, previous, _)) = self.last_mpd.as_ref() else {
            self.active_period_idx = next_idx;
            self.active_period_id = next.id.clone();
            self.evicted_period_offset_secs = 0.0;
            return Ok(());
        };
        if let Some((idx, new_offset)) =
            self.find_matching_period(mpd, self.preferred_layer.as_deref())
            && join.is_none_or(|desired| desired == idx)
        {
            self.active_period_idx = idx;
            self.evicted_period_offset_secs = new_offset;
            return Ok(());
        }

        // A successor can supply the first known end for an evicted open Period.
        let old_idx = self.active_period_idx;
        let old_offset = self.evicted_period_offset_secs;
        let duration =
            timeline::period_bound_duration_secs(previous, old_idx, old_offset).or_else(|| {
                let start = timeline::abs_period_start_secs(previous, old_idx, old_offset);
                let end = mpd.periods.first()?.start?.as_secs_f64();
                (end > start).then_some(end - start)
            });
        let ast_shift = Self::ast_shift_secs(previous, mpd);
        let new_offset = self.shifted_base_offset(previous, old_idx + 1, ast_shift);
        self.advance_to_period(mpd, next_idx, duration)?;
        self.evicted_period_offset_secs = new_offset;
        Ok(())
    }

    pub(super) fn advance_to_period(
        &mut self,
        mpd: &Mpd,
        next_idx: usize,
        evicted_duration: Option<f64>,
    ) -> DashClientResult<()> {
        let primary = self
            .primary
            .schedule
            .pending_at_boundary(evicted_duration)?;
        let audio = match &self.audio {
            Some(track) => track.schedule.pending_at_boundary(evicted_duration)?,
            None => None,
        };
        let losses = [primary, audio].into_iter().flatten();
        if self.require_complete
            && let Some((number, _)) = losses.clone().min()
        {
            return Err(DashClientError::MissingSegment { number });
        }
        self.segments_skipped = losses.fold(self.segments_skipped, |n, (_, count)| {
            n.saturating_add(count)
        });
        self.active_period_idx = next_idx;
        self.active_period_id = mpd.periods[next_idx].id.clone();
        self.join_anchor = None;
        self.primary.schedule.reset_for_new_period(true);
        if let Some(track) = &mut self.audio {
            track.schedule.reset_for_new_period(audio.is_some());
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

#[allow(clippy::too_many_arguments)]
fn same_active_tracks(
    old_period: &Period,
    cand_period: &Period,
    active_primary_rep: Option<&str>,
    active_audio_rep: Option<&str>,
    primary_extent: Option<TrackExtent>,
    audio_extent: Option<TrackExtent>,
    primary_consumed: Option<u64>,
    audio_consumed: Option<u64>,
) -> bool {
    let Ok((old_primary, old_audio)) = selection::select_representations_with_audio_for(
        old_period,
        active_primary_rep,
        active_audio_rep,
    ) else {
        return false;
    };
    let Ok((next_primary, next_audio)) = selection::select_representations_with_audio_for(
        cand_period,
        active_primary_rep,
        active_audio_rep,
    ) else {
        return false;
    };
    same_source(old_primary, next_primary, primary_extent, primary_consumed)
        && match (old_audio, next_audio) {
            (None, None) => true,
            (Some(old), Some(next)) => same_source(old, next, audio_extent, audio_consumed),
            _ => false,
        }
}

fn same_passive_tracks(old_period: &Period, cand_period: &Period, preferred: Option<&str>) -> bool {
    let Ok((old_p, old_a)) = selection::select_representations_for(old_period, preferred) else {
        return false;
    };
    let Ok((next_p, next_a)) = selection::select_representations_for(cand_period, preferred) else {
        return false;
    };
    passive_source_can_continue(old_p, next_p)
        && match (old_a, next_a) {
            (None, None) => true,
            (Some(oa), Some(na)) => passive_source_can_continue(oa, na),
            _ => false,
        }
}

fn same_template_header(old: selection::Selection<'_>, next: selection::Selection<'_>) -> bool {
    old.aset.base_url == next.aset.base_url
        && old.rep.base_url == next.rep.base_url
        && old.template.initialization == next.template.initialization
        && old.template.media == next.template.media
        && old.template.timescale == next.template.timescale
        && old.template.presentation_time_offset.unwrap_or(0)
            == next.template.presentation_time_offset.unwrap_or(0)
}

fn same_source(
    old: selection::Selection<'_>,
    next: selection::Selection<'_>,
    old_extent: Option<TrackExtent>,
    consumed: Option<u64>,
) -> bool {
    if !same_template_header(old, next) {
        return false;
    }
    if let Some(extent) = old_extent
        && !extent.can_continue_to(next.template)
    {
        return false;
    }

    let next = next.template;
    // startNumber is the moving lower bound. An overlapping or advancing window
    // retains the watermark. A finite timeline wholly below it has restarted.
    let Some(last) = consumed else { return true };
    if next.timeline.is_empty() || next.start_number >= last {
        return true;
    }
    let mut exclusive_end = next.start_number;
    for entry in &next.timeline {
        let repeat = entry.r.unwrap_or(0);
        if repeat < 0 {
            return true;
        }
        exclusive_end = exclusive_end.saturating_add(repeat as u64 + 1);
        if exclusive_end > last {
            return true;
        }
    }
    false
}

fn finite_timeline_bounds(tpl: &SegmentTemplate) -> Option<(u64, u64, u64)> {
    let first = tpl.timeline.first()?;
    let pto = tpl.presentation_time_offset.unwrap_or(0);
    let first_t = first.t.unwrap_or(pto);
    let mut cur_t: Option<u64> = None;
    let mut end_t = first_t;
    let mut excl_num = tpl.start_number;
    for entry in &tpl.timeline {
        let r = entry.r.unwrap_or(0);
        if r < 0 {
            return None;
        }
        let count = (r as u64).saturating_add(1);
        let t0 = entry.t.or(cur_t).unwrap_or(pto);
        let next_t = t0.saturating_add(count.saturating_mul(entry.d));
        cur_t = Some(next_t);
        end_t = end_t.max(next_t);
        excl_num = excl_num.saturating_add(count);
    }
    Some((first_t, end_t, excl_num))
}

fn passive_source_can_continue(
    old: selection::Selection<'_>,
    next: selection::Selection<'_>,
) -> bool {
    if !same_template_header(old, next) {
        return false;
    }
    if old.template.duration.is_some() != next.template.duration.is_some() {
        return false;
    }
    if next.template.start_number < old.template.start_number {
        return false;
    }
    if let (Some((old_first_t, old_end, old_excl)), Some((next_first_t, next_end, next_excl))) = (
        finite_timeline_bounds(old.template),
        finite_timeline_bounds(next.template),
    ) {
        return next_first_t >= old_first_t && next_end >= old_end && next_excl >= old_excl;
    }
    true
}
