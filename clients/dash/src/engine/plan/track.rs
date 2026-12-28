//! Plan one track at its retained cursor and the Period's shared join time.
use dash_formats::types::{MpdType, SegmentTemplate};

use super::{
    DashAction, DashTrackRole, JoinAnchor, PeriodPlan, Selection, TrackSchedule, TrackSchedulePlan,
    expand_available_segments, join_preserving_query, resolve_representation_base_url,
};
use crate::{
    engine::timeline::{ExpandedSegment, MediaTime},
    errors::{DashClientError, DashClientResult, ManifestError},
};

impl PeriodPlan<'_> {
    pub(super) fn track(
        &mut self,
        role: DashTrackRole,
        track: &mut TrackSchedule,
        selected: &Selection<'_>,
    ) -> DashClientResult<TrackSchedulePlan> {
        let Self {
            mode,
            require_complete,
            fetched_url,
            mpd,
            period_idx,
            clock,
            period_origin,
            ref mut join_anchor,
            ref mut remaining_budget,
        } = *self;
        let is_live = mpd.mpd_type == MpdType::Dynamic;
        let pre_period_start = is_live && clock.elapsed.is_some_and(|e| e < 0.0);
        let period = &mpd.periods[period_idx];

        let Selection {
            aset,
            rep,
            template: ref tpl,
        } = *selected;
        let base = resolve_representation_base_url(fetched_url, mpd, period, aset, rep)?;

        let rep_changed = track
            .representation
            .as_ref()
            .is_some_and(|old| old != &rep.id);
        let mut switch_state = None;
        if rep_changed {
            let cursor = track
                .initial_sync_done
                .then(|| track.media_cursor())
                .flatten();
            let old_next_expected = track.next_expected_number;
            track.committed_init_url = None;
            track.consumed_segments.clear();
            track.missing_attempts.clear();
            track.segment_intervals.clear();
            track.last_consumed_number = None;
            track.next_expected_number = None;
            track.declared_through = None;
            switch_state = Some((cursor, old_next_expected));
        }
        let initialization = selected.initialization()?;
        let mpeg_audio = initialization
            .as_ref()
            .and_then(|_| selected.isoff_mpeg_audio(&mpd.profiles));
        if track.mpeg_audio != mpeg_audio {
            // A repeated URL does not prove that an earlier initialization
            // still satisfies the manifest's new codec or profile.
            track.committed_init_url = None;
            track.mpeg_audio = mpeg_audio;
        }
        let init_url = if let Some(init_rel) = initialization {
            let resolved = join_preserving_query(&base, &init_rel)?;
            if !pre_period_start && track.committed_init_url.as_ref() != Some(&resolved) {
                Some(resolved)
            } else {
                None
            }
        } else {
            None
        };

        let ll_cte = selected.chunked(mode, is_live);

        let target_seg_secs = selected.estimated_segment_secs();
        let window = expand_available_segments(
            clock,
            selected,
            period_origin,
            ll_cte,
            Some(track),
            track.last_consumed_number,
            remaining_budget,
        )?;

        let mut available = window.available;
        let has_video = !selected.audio_only();
        track.period_complete = window.period_closed && window.covers_period;
        track.extent = window.extent;
        track.declared_through = if rep_changed {
            window.declared_through
        } else {
            track.declared_through.max(window.declared_through)
        };
        if role == DashTrackRole::Primary && has_video && rep_changed {
            track.awaiting_video_keyframe = true;
            track.progress.begin_video_switch();
        }
        track.representation = Some(rep.id.clone());
        for seg in &available {
            track.segment_intervals.insert(seg.number, seg.interval);
        }

        let newly_skipped = if let Some((switch_cursor, old_next_expected)) = switch_state {
            track.reconcile_switched_window(
                &available,
                tpl,
                switch_cursor,
                old_next_expected,
                has_video,
                require_complete,
            )?
        } else {
            track.reconcile_window(&available, tpl.start_number, has_video, require_complete)?
        };

        let active = is_live && !window.period_closed;
        if active && !ll_cte && tpl.availability_time_complete == Some(false) {
            // In standard non-CTE mode, avoid blocking on the still-active trailing CTE segment.
            available.pop();
        }

        // Pick the primary live edge once. A clipped window can begin well
        // inside a Period even if its first entry is the only available one.
        let start_idx = if track.initial_sync_done || !is_live {
            0
        } else if role == DashTrackRole::Primary {
            let index = available.len().saturating_sub(if ll_cte { 1 } else { 2 });
            if let Some(seg) = available.get(index) {
                **join_anchor = Some(JoinAnchor::from_interval(seg.interval));
            }
            index
        } else if let Some(target) = **join_anchor {
            // The containing audio segment may start before the video. Never
            // round forward across even a single short audio segment.
            available
                .iter()
                .rposition(|seg| JoinAnchor::from_interval(seg.interval).at_or_before(target))
                .unwrap_or(0)
        } else {
            // An audio announcement alone cannot choose the video's join time.
            available.clear();
            0
        };

        let mut segments = Vec::new();
        let last_idx = available.len().saturating_sub(1);
        for (offset, seg) in available[start_idx..].iter().enumerate() {
            let abs_idx = start_idx + offset;
            let is_newer = track
                .last_consumed_number
                .is_none_or(|last| seg.number > last);
            if is_newer && !track.consumed_segments.contains(&seg.number) {
                let media_rel = selected.media(seg.number, seg.raw_time)?;
                let seg_url = join_preserving_query(&base, &media_rel)?;
                track.next_expected_number.get_or_insert(seg.number);
                track.declared_through = track.declared_through.max(Some(seg.number));
                let chunked = active && ll_cte && abs_idx == last_idx;
                segments.push(DashAction::FetchSegment {
                    role,
                    url: seg_url,
                    number: seg.number,
                    chunked,
                });
            }
        }

        if !available.is_empty() || !is_live {
            track.initial_sync_done = true;
        }
        Ok(TrackSchedulePlan {
            skipped: newly_skipped,
            init_url,
            segments,
            ll_cte,
            target_seg_secs,
        })
    }
}

impl TrackSchedule {
    /// Same stable resource and same raw time at the last consumed number
    /// prove that a changed final PTO rebases the MPD, not the media.
    pub(super) fn continue_final_clock(&mut self, old: &Self, plan: &TrackSchedulePlan) -> bool {
        if !old.has_delivered_period_media()
            || self.representation != old.representation
            || self.last_consumed_number != old.last_consumed_number
            || plan.init_url.is_some()
        {
            return false;
        }
        let (Some(number), Some(before), Some(after)) =
            (old.last_consumed_number, old.extent, self.extent)
        else {
            return false;
        };
        let (before, after) = (before.self_origin(), after.self_origin());
        let Some((a, b)) = old
            .segment_intervals
            .get(&number)
            .zip(self.segment_intervals.get(&number))
        else {
            return false;
        };
        if before.timescale != after.timescale
            || before.ticks == after.ticks
            || a.timescale != before.timescale
            || b.timescale != after.timescale
            || u128::from(a.start_ticks) + u128::from(before.ticks)
                != u128::from(b.start_ticks) + u128::from(after.ticks)
        {
            return false;
        }
        // The output shift is already pinned to the previously delivered
        // samples. Only the cursor used to select segments is Period-relative.
        self.consumed_media_end = Some(b.end());
        true
    }

    /// Realign raw decode epochs, never the first sample. A rendition that
    /// starts late in the Period must keep that delay.
    pub(super) fn align_output_to(&mut self, reference: &Self) -> DashClientResult<()> {
        if let (Some(anchor), Some(local)) = (reference.extent, self.extent) {
            let delta = anchor.self_origin().as_ns() - local.self_origin().as_ns();
            self.timestamp_shift_ns = reference.timestamp_shift_ns.checked_add(delta).ok_or(
                DashClientError::InvalidManifest(ManifestError::TimeShiftOverflow),
            )?;
        }
        Ok(())
    }

    /// Translate the Period-relative media cursor onto a newly selected Representation's
    /// expanded segment intervals without carrying over old representation `$Number$` cursors.
    fn reconcile_switched_window(
        &mut self,
        available: &[ExpandedSegment],
        tpl: &SegmentTemplate,
        switch_cursor: Option<MediaTime>,
        old_next_expected: Option<u64>,
        has_video: bool,
        require_complete: bool,
    ) -> DashClientResult<u64> {
        let Some(cursor) = switch_cursor else {
            if let Some(first) = available.first() {
                self.segment_intervals.retain(|&num, _| num >= first.number);
            }
            return Ok(0);
        };
        let mut newly_skipped = 0u64;
        if let Some(idx) = available
            .iter()
            .position(|seg| seg.interval.end().cmp_rational(cursor) == std::cmp::Ordering::Greater)
        {
            if idx > 0 {
                self.advance_consumed_watermark_to(available[idx - 1].number);
            }
            let target_seg = &available[idx];
            self.next_expected_number = Some(target_seg.number);
            if target_seg.interval.start().cmp_rational(cursor) == std::cmp::Ordering::Greater {
                if require_complete {
                    let number = old_next_expected.unwrap_or(target_seg.number);
                    return Err(DashClientError::MissingSegment { number });
                }
                let cursor_ticks = (u128::from(cursor.ticks) * u128::from(tpl.timescale))
                    / u128::from(cursor.timescale.max(1));
                let cursor_ticks = u64::try_from(cursor_ticks).unwrap_or(u64::MAX);
                let gap_ticks = target_seg.interval.start_ticks.saturating_sub(cursor_ticks);
                let seg_d = tpl
                    .duration
                    .filter(|&d| d > 0)
                    .or_else(|| {
                        Some(
                            target_seg
                                .interval
                                .end_ticks
                                .saturating_sub(target_seg.interval.start_ticks),
                        )
                        .filter(|&d| d > 0)
                    })
                    .unwrap_or_else(|| tpl.timescale.max(1));
                newly_skipped = gap_ticks.div_ceil(seg_d).max(1);
                self.awaiting_video_keyframe = has_video;
                self.consumed_media_end = Some(target_seg.interval.start());
            }
        } else if let Some(last_seg) = available.last() {
            self.advance_consumed_watermark_to(last_seg.number);
        } else {
            self.next_expected_number = Some(tpl.start_number);
        }
        if let Some(first) = available.first() {
            self.segment_intervals.retain(|&num, _| num >= first.number);
        }
        Ok(newly_skipped)
    }

    /// Reconcile missing or clipped segments before deferring the active CTE
    /// tail. The same cursor check applies when preparing a candidate layer.
    fn reconcile_window(
        &mut self,
        available: &[ExpandedSegment],
        start_number: u64,
        has_video: bool,
        require_complete: bool,
    ) -> DashClientResult<u64> {
        let mut newly_skipped = 0;
        if self.initial_sync_done {
            // A continuation starts at the template's own first number.
            // Availability clipping may already have removed that prefix.
            self.next_expected_number.get_or_insert(start_number);
            let mut evicted_failed: Vec<u64> = self
                .missing_attempts
                .keys()
                .copied()
                .filter(|&num| !available.iter().any(|seg| seg.number == num))
                .collect();
            evicted_failed.sort_unstable();

            let gap_start = available.first().and_then(|first| {
                self.next_expected_number.map(|exp| {
                    (
                        self.last_consumed_number
                            .map_or(exp, |last| exp.max(last.saturating_add(1))),
                        first.number,
                    )
                })
            });

            if require_complete {
                let mut earliest_missing = evicted_failed.first().copied();
                if let Some((start, min_msn)) = gap_start
                    && start < min_msn
                {
                    let mut accounted_above: Vec<u64> = self
                        .consumed_segments
                        .iter()
                        .copied()
                        .filter(|&m| m >= start && m < min_msn)
                        .collect();
                    accounted_above.sort_unstable();
                    if (accounted_above.len() as u64) < (min_msn - start) {
                        let mut candidate = start;
                        for &acc in &accounted_above {
                            if acc == candidate {
                                candidate += 1;
                            } else if acc > candidate {
                                break;
                            }
                        }
                        earliest_missing =
                            Some(earliest_missing.map_or(candidate, |e| e.min(candidate)));
                    }
                }
                if let Some(number) = earliest_missing {
                    return Err(DashClientError::MissingSegment { number });
                }
            } else {
                for num in evicted_failed {
                    self.missing_attempts.remove(&num);
                    self.mark_segment_consumed(num);
                    newly_skipped += 1;
                    self.awaiting_video_keyframe = has_video;
                }
                if let Some((start, min_msn)) = gap_start
                    && start < min_msn
                {
                    let accounted_in_gap = self
                        .consumed_segments
                        .iter()
                        .filter(|&&m| m >= start && m < min_msn)
                        .count() as u64;
                    let skipped_in_gap = (min_msn - start).saturating_sub(accounted_in_gap);
                    if skipped_in_gap > 0 {
                        newly_skipped += skipped_in_gap;
                        self.awaiting_video_keyframe = has_video;
                    }
                    if let Some(first) = available.first() {
                        let min_start = first.interval.start();
                        self.consumed_media_end = Some(
                            self.consumed_media_end
                                .map_or(min_start, |prev| prev.max_rational(min_start)),
                        );
                    }
                    self.advance_consumed_watermark_to(min_msn - 1);
                }
            }
        }

        if let Some(first) = available.first() {
            let min_msn = first.number;
            self.consumed_segments.retain(|&num| num >= min_msn);
            self.missing_attempts.retain(|&num, _| num >= min_msn);
            self.segment_intervals.retain(|&num, _| num >= min_msn);
        }

        Ok(newly_skipped)
    }
}
