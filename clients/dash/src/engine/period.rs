//! Match the active Period across MPD reloads and settle both tracks before reusing numbers.
use dash_formats::{mpd::Mpd, types::Period};

use super::{DashPullEngine, TrackSchedule, selection, timeline};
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

    pub(super) fn matching_period(&self, mpd: &Mpd, preferred: Option<&str>) -> Option<usize> {
        let (_, previous, _) = self.last_mpd.as_ref()?;
        if let Some(id) = &self.active_period_id {
            return mpd.periods.iter().position(|p| p.id.as_ref() == Some(id));
        }
        let old = previous.periods.get(self.active_period_idx)?;
        let old_start = timeline::effective_period_start_secs(previous, self.active_period_idx);
        let old_tracks = selection::select_representations_for(old, preferred).ok()?;
        let mut implicit_match = None;
        for (idx, candidate) in mpd.periods.iter().enumerate() {
            if candidate.id.is_some() || old.base_url != candidate.base_url {
                continue;
            }
            let same_start = timeline::effective_period_start_secs(mpd, idx) == old_start;
            if !same_start && (old.start.is_some() || candidate.start.is_some()) {
                continue;
            }
            let implicit = old.start.is_none() && candidate.start.is_none();
            if implicit
                && let (Some(before), Some(after)) = (old.duration, candidate.duration)
                && before != after
            {
                continue;
            }
            if !same_tracks(
                old_tracks,
                candidate,
                preferred,
                self.primary
                    .schedule
                    .last_consumed_number
                    .filter(|_| implicit),
            ) {
                continue;
            }
            if same_start {
                return Some(idx);
            }
            // Removing preceding anonymous Periods may shift the inferred start.
            implicit_match.get_or_insert(idx);
        }
        implicit_match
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
            return Ok(());
        };
        if let Some(idx) = self.matching_period(mpd, self.preferred_layer.as_deref())
            && join.is_none_or(|desired| desired == idx)
        {
            self.active_period_idx = idx;
            return Ok(());
        }

        // A successor can supply the first known end for an evicted open Period.
        let old_idx = self.active_period_idx;
        let duration = timeline::period_bound_duration_secs(previous, old_idx).or_else(|| {
            let start = timeline::effective_period_start_secs(previous, old_idx);
            let end = mpd.periods.first()?.start?.as_secs_f64();
            (end > start).then_some(end - start)
        });
        self.advance_to_period(mpd, next_idx, duration)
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
        self.primary
            .schedule
            .reset_for_new_period(primary.is_some());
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

fn same_tracks(
    (primary, audio): (selection::Selection<'_>, Option<selection::Selection<'_>>),
    candidate: &Period,
    preferred: Option<&str>,
    consumed: Option<u64>,
) -> bool {
    let Ok((next_primary, next_audio)) =
        selection::select_representations_for(candidate, preferred)
    else {
        return false;
    };
    same_source(primary, next_primary, consumed)
        && match (audio, next_audio) {
            (None, None) => true,
            (Some(old), Some(next)) => same_source(old, next, None),
            _ => false,
        }
}

fn same_source(
    old: selection::Selection<'_>,
    next: selection::Selection<'_>,
    consumed: Option<u64>,
) -> bool {
    if old.aset.base_url != next.aset.base_url
        || old.rep.base_url != next.rep.base_url
        || old.template.initialization != next.template.initialization
        || old.template.media != next.template.media
        || old.template.timescale != next.template.timescale
        || old.template.presentation_time_offset.unwrap_or(0)
            != next.template.presentation_time_offset.unwrap_or(0)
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
