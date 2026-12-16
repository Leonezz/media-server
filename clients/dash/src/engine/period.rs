//! Match the active Period across MPD reloads and settle both tracks before reusing numbers.
use dash_formats::{mpd::Mpd, types::Period};

use super::{
    DashPullEngine, TrackSchedule,
    selection::{Selection, select_representations_for, select_representations_with_audio_for},
    timeline,
};
use crate::errors::{DashClientError, DashClientResult};

/// Determine the window origin once. Preflight and scheduling must charge the
/// same segments, including on the first refresh after an entire Period exits.
#[derive(Clone, Copy)]
pub(super) struct PeriodRefresh {
    pub(super) index: usize,
    pub(super) offset_secs: f64,
    transition: Transition,
}

#[derive(Clone, Copy)]
enum Transition {
    First,
    Resume,
    Replace { duration: Option<f64> },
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
                self.transition = Transition::Replace { duration: None };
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

    pub(super) fn period_refresh(&self, mpd: &Mpd) -> PeriodRefresh {
        let Some((_, previous, _)) = self.last_mpd.as_ref() else {
            return PeriodRefresh {
                index: 0,
                offset_secs: 0.0,
                transition: Transition::First,
            };
        };
        let shift = ast_shift_secs(previous, mpd);
        let old_idx = self.active_period_idx;
        let old_offset = self.evicted_period_offset_secs;
        let old_start = timeline::abs_period_start_secs(previous, old_idx, old_offset);

        // A durable ID identifies the Period even when the manifest drops its prefix.
        // For anonymous Periods only the active media and its predecessors provide
        // evidence. A future announcement may be replaced or withdrawn at any time.
        let offset_for = |index: usize| {
            let evicted = old_idx.saturating_sub(index);
            (timeline::abs_period_start_secs(previous, evicted, old_offset) - shift).max(0.0)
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
                let start = timeline::abs_period_start_secs(mpd, idx, offset_for(idx));
                if (start + shift - old_start).abs() > 1e-6 {
                    return false;
                }
                let evicted = old_idx - idx;
                previous.periods[evicted..old_idx]
                    .iter()
                    .zip(&mpd.periods[..idx])
                    .all(|(before, after)| {
                        same_predecessor(before, after, self.preferred_layer.as_deref())
                    })
                    && self.same_active_tracks(old, candidate)
            })
        };
        if let Some(index) = matched {
            return PeriodRefresh {
                index,
                offset_secs: offset_for(index),
                transition: Transition::Resume,
            };
        }

        // Convert the successor's start to the old clock before settling a
        // previously open Period. The new window itself uses the new clock.
        let duration =
            timeline::period_bound_duration_secs(previous, old_idx, old_offset).or_else(|| {
                let end = mpd.periods.first()?.start?.as_secs_f64() + shift;
                (end > old_start).then_some(end - old_start)
            });
        PeriodRefresh {
            index: 0,
            offset_secs: (old_start + duration.unwrap_or(0.0) - shift).max(0.0),
            transition: Transition::Replace { duration },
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
        same_source(old, new, primary)
            && match (old_audio, new_audio) {
                (None, _) => true,
                (Some(old), Some(new)) => audio.is_none_or(|track| same_source(old, new, track)),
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
            Transition::Replace { duration } => {
                self.advance_to_period(mpd, refresh.index, duration)?
            }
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

fn same_source(old: Selection<'_>, next: Selection<'_>, track: &TrackSchedule) -> bool {
    same_template_header(old, next)
        && track
            .extent
            .filter(|_| track.initial_sync_done)
            .is_none_or(|extent| extent.can_continue_to(old.template, next.template))
}

fn same_predecessor(old: &Period, next: &Period, preferred: Option<&str>) -> bool {
    if old.id.is_some() || next.id.is_some() {
        return old.id == next.id;
    }
    let (Ok((before, _)), Ok((after, _))) = (
        select_representations_for(old, preferred),
        select_representations_for(next, preferred),
    ) else {
        return false;
    };
    old.base_url == next.base_url && same_template_header(before, after)
}

fn same_template_header(old: Selection<'_>, next: Selection<'_>) -> bool {
    old.aset.base_url == next.aset.base_url
        && old.rep.base_url == next.rep.base_url
        && old.template.initialization == next.template.initialization
        && old.template.media == next.template.media
        && old.template.timescale == next.template.timescale
        && old.template.presentation_time_offset.unwrap_or(0)
            == next.template.presentation_time_offset.unwrap_or(0)
}
