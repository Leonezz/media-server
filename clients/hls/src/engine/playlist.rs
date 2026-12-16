//! Reconcile each playlist window with committed segment and part progress.
use super::{
    HlsPullEngine, HlsPullMode, HlsTrackRole, HlsTrackState, MIN_RELOAD_DELAY, PendingReload,
    PlaylistProgress, Step, segments::SegmentPlan, strip_hls_query, with_ll_hls_query,
};
use crate::errors::{HlsClientError, HlsClientResult};
use hls_formats::{playlist::MediaPlaylist, types::PreloadHintType};
use httpfmp4_client::segmented::reload_duration;
use url::Url;

impl HlsPullEngine {
    pub(super) fn schedule_media_playlist(
        &mut self,
        role: HlsTrackRole,
        fetched_url: &Url,
        media: &MediaPlaylist,
    ) -> HlsClientResult<()> {
        let mode = self.mode;
        let require_complete = self.require_complete;
        let use_ll = mode == HlsPullMode::AutoLowLatency
            && (!media.trailing_parts.is_empty()
                || media.segments.iter().any(|s| !s.parts.is_empty()));
        let too_long = || HlsClientError::InvalidPlaylist("reload delay exceeds the timer range");
        let target = reload_duration(media.target_duration.max(1) as f64).ok_or_else(too_long)?;
        let part =
            reload_duration(media.part_inf.map_or(0.5, |p| p.part_target)).ok_or_else(too_long)?;
        let mut newly_skipped_segments = 0u64;
        let mut newly_skipped_parts = 0u64;
        let max_msn_limit = (role == HlsTrackRole::Audio)
            .then(|| self.audio_hold_limit())
            .flatten();
        let schedule_res: HlsClientResult<Option<Vec<Step>>> = (|| {
            let Some(track) = self.track_mut(role) else {
                return Ok(None);
            };
            let cleaned_base = strip_hls_query(fetched_url);
            if track.media_url.is_none() {
                track.media_url = Some(cleaned_base.clone());
            }

            let min_window_msn = media.segments.first().map_or(media.media_sequence, |s| {
                s.sequence.min(media.media_sequence)
            });
            let trailing_msn = compute_trailing_msn(media);
            let first_present_msn = media.segments.first().map_or(trailing_msn, |s| s.sequence);

            // If a server returned an `#EXT-X-SKIP` delta playlist that omitted the `#EXT-X-MAP` we still
            // need or skipped past unconsumed segments, perform one full non-skip playlist reload
            // BEFORE overwriting `last_media`, evaluating missing/evicted segments, or pruning retry records.
            if media.skip.is_some() {
                let media_disc_seq = media.discontinuity_sequence.unwrap_or_default();
                let first_has_own_map = if let Some(first) = media.segments.first() {
                    first.init_map.is_some()
                } else {
                    media.trailing_init_map.is_some()
                };
                let has_start_map = media.init_map.is_some() || first_has_own_map;
                let has_pre_disc_start_map = media.init_map.is_some()
                    || if let Some(first) = media.segments.first() {
                        !first.discontinuity && first.init_map.is_some()
                    } else {
                        !media.trailing_discontinuity && media.trailing_init_map.is_some()
                    };
                let missed_unconsumed = track.initial_sync_done
                    && (track
                        .next_expected_msn
                        .is_some_and(|exp| exp < first_present_msn)
                        || track
                            .last_consumed_msn
                            .is_some_and(|last| last.saturating_add(1) < first_present_msn));
                let missing_init = track.committed_init.is_none() && !has_start_map;
                let ambiguous_discontinuity = track.observed_discontinuity_sequence
                    > media_disc_seq
                    || track.committed_init.as_ref().is_some_and(|init| {
                        init.discontinuity_sequence > media_disc_seq
                            || ((init.discontinuity_sequence
                                != track.observed_discontinuity_sequence
                                || init.discontinuity_sequence != media_disc_seq)
                                && !has_pre_disc_start_map)
                    });
                let skipped_uncommitted_map =
                    track
                        .latest_observed_map
                        .as_ref()
                        .is_some_and(|(obs_msn, obs_init)| {
                            obs_init.discontinuity_sequence == media_disc_seq
                                && *obs_msn > media.media_sequence
                                && *obs_msn < first_present_msn
                                && track.committed_init.as_ref() != Some(obs_init)
                                && !first_has_own_map
                        });
                if missed_unconsumed
                    || missing_init
                    || ambiguous_discontinuity
                    || skipped_uncommitted_map
                {
                    if track.reloaded_for_skip {
                        return Err(HlsClientError::InvalidPlaylist(
                            "full playlist required to resolve EXT-X-SKIP",
                        ));
                    }
                    track.reloaded_for_skip = true;
                    let reload_url = track
                        .media_url
                        .clone()
                        .unwrap_or_else(|| cleaned_base.clone());
                    track.pending_reload =
                        Some(PendingReload::Immediate(strip_hls_query(&reload_url)));
                    return Ok(Some(Vec::new()));
                }
            } else {
                track.reloaded_for_skip = false;
            }

            track.last_media = Some((fetched_url.clone(), media.clone()));

            // Remove any previously queued actions for this role before re-planning from the playlist.
            let mut new_actions: Vec<Step> = Vec::new();
            track.end_list_seen = media.end_list;
            track.target_duration = media.target_duration.max(1);
            track.reload_interval = if use_ll { part } else { target };

            for seg in &media.segments {
                if !seg.parts.is_empty() {
                    let cnt = seg.parts.len() as u32;
                    track.known_segment_part_counts.insert(seg.sequence, cnt);
                    if track.next_expected_part == Some((seg.sequence, cnt)) {
                        track.mark_segment_consumed(seg.sequence);
                    }
                }
            }

            // Detect uncompleted segments or partial segments that slid out of the reloaded
            // playlist window BEFORE pruning retry state!
            if track.initial_sync_done {
                // A whole segment can replace the part that was being retried.
                // Transfer the work before deciding that the part was evicted.
                // A whole MSN below the window is accounted for once via
                // next_expected_part, even when a 404 was already pending.
                track.missing_part_attempts.retain(|&(msn, _), _| {
                    msn >= first_present_msn
                        && !media
                            .segments
                            .iter()
                            .any(|s| s.sequence == msn && s.parts.is_empty())
                });
                let mut evicted_parts: Vec<(u64, u32)> = track
                    .missing_part_attempts
                    .keys()
                    .copied()
                    .filter(|&(pm, pp)| !playlist_contains_part(media, trailing_msn, pm, pp))
                    .collect();
                evicted_parts.sort_unstable();
                for (pm, pp) in evicted_parts {
                    if require_complete {
                        return Err(HlsClientError::MissingPart { msn: pm, part: pp });
                    }
                    track.missing_part_attempts.remove(&(pm, pp));
                    track.mark_part_consumed(pm, pp);
                    newly_skipped_parts += 1;
                    track.require_random_access();
                }

                let mut evicted_segs: Vec<u64> = track
                    .missing_segment_attempts
                    .keys()
                    .copied()
                    .filter(|&m| !media.segments.iter().any(|s| s.sequence == m))
                    .collect();
                evicted_segs.sort_unstable();

                if let Some((pm, pp)) = track.next_expected_part
                    && pm < first_present_msn
                {
                    // A trailing part list is not proof that the segment ended.
                    // A complete list would already have advanced the watermark.
                    if require_complete {
                        return Err(HlsClientError::MissingPart { msn: pm, part: pp });
                    }
                    let remaining = track
                        .known_segment_part_counts
                        .get(&pm)
                        .map_or(1, |cnt| cnt.saturating_sub(pp));
                    newly_skipped_parts += u64::from(remaining);
                    track.mark_segment_consumed(pm);
                    track.require_random_access();
                }

                let accounted_floor = match (
                    track.last_consumed_msn,
                    track.last_consumed_part.map(|(pm, _)| pm),
                ) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
                let gap_start = track
                    .next_expected_msn
                    .map(|exp_msn| match accounted_floor {
                        Some(floor) => exp_msn.max(floor.saturating_add(1)),
                        None => exp_msn,
                    });

                if require_complete {
                    let mut earliest_missing = evicted_segs.first().copied();
                    if let Some(start) = gap_start
                        && start < first_present_msn
                    {
                        let mut accounted_above: Vec<u64> = track
                            .consumed_segments
                            .iter()
                            .copied()
                            .chain(track.consumed_parts.iter().map(|&(pm, _)| pm))
                            .filter(|&m| m >= start && m < first_present_msn)
                            .collect();
                        accounted_above.sort_unstable();
                        accounted_above.dedup();
                        if (accounted_above.len() as u64) < (first_present_msn - start) {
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
                    if let Some(msn) = earliest_missing {
                        return Err(HlsClientError::MissingSegment { msn });
                    }
                } else {
                    for m in evicted_segs {
                        track.missing_segment_attempts.remove(&m);
                        track.consumed_segments.insert(m);
                        newly_skipped_segments += 1;
                        track.require_random_access();
                    }
                    if let Some(start) = gap_start
                        && start < first_present_msn
                    {
                        let mut accounted_above: Vec<u64> = track
                            .consumed_segments
                            .iter()
                            .copied()
                            .chain(track.consumed_parts.iter().map(|&(pm, _)| pm))
                            .filter(|&m| m >= start && m < first_present_msn)
                            .collect();
                        accounted_above.sort_unstable();
                        accounted_above.dedup();
                        let skipped_in_gap = (first_present_msn - start)
                            .saturating_sub(accounted_above.len() as u64);
                        if skipped_in_gap > 0 {
                            newly_skipped_segments += skipped_in_gap;
                            track.require_random_access();
                        }
                        track.advance_consumed_watermark_to(first_present_msn - 1);
                    }
                }
            }

            track.consumed_segments.retain(|&seq| seq >= min_window_msn);
            track
                .consumed_parts
                .retain(|&(msn, _)| msn >= min_window_msn);
            track
                .known_segment_part_counts
                .retain(|&seq, _| seq >= min_window_msn);
            track
                .missing_segment_attempts
                .retain(|&seq, _| seq >= min_window_msn);
            track
                .missing_part_attempts
                .retain(|&(msn, _), _| msn >= min_window_msn);

            let current_progress = PlaylistProgress {
                trailing_msn,
                trailing_parts_len: media.trailing_parts.len(),
                last_seg_parts_len: media.segments.last().map_or(0, |s| s.parts.len()),
                end_list: media.end_list,
            };
            let advanced = track.last_progress != Some(current_progress);
            track.last_progress = Some(current_progress);

            let mut plan = SegmentPlan::new(fetched_url, media, track)?;
            if use_ll {
                plan.schedule_ll_track(
                    track,
                    media,
                    trailing_msn,
                    max_msn_limit,
                    &mut new_actions,
                )?;
            } else {
                plan.schedule_standard_track(track, media, max_msn_limit, &mut new_actions)?;
            }
            let final_disc_seq = plan.discontinuity_sequence();
            plan.finish_map_tracking(track);
            track.observed_discontinuity_sequence =
                track.observed_discontinuity_sequence.max(final_disc_seq);
            if (!media.segments.is_empty() || !media.trailing_parts.is_empty())
                && new_actions.is_empty()
                && track.active_discontinuity_sequence.is_none()
            {
                track.active_discontinuity_sequence = Some(final_disc_seq);
            }

            let queued_media_count = new_actions.len();
            if !media.segments.is_empty() || !media.trailing_parts.is_empty() || media.end_list {
                track.initial_sync_done = true;
            }

            if media.end_list {
                track.pending_reload = None;
            } else {
                let base = track.media_url.as_ref().unwrap_or(&cleaned_base);
                track.pending_reload = Some(build_reload_plan(
                    mode,
                    track,
                    base,
                    media,
                    advanced,
                    queued_media_count,
                ));
            }
            Ok(Some(new_actions))
        })();

        self.segments_skipped += newly_skipped_segments;
        self.parts_skipped += newly_skipped_parts;
        match schedule_res {
            Ok(Some(new_actions)) => {
                if role == HlsTrackRole::Primary {
                    if self.primary.has_exhausted_endlist() {
                        let change_audio = self
                            .pending_variant
                            .as_ref()
                            .is_some_and(|p| self.changes_audio(p.audio.as_ref()));
                        if self.is_audio_caught_up_for_switch(change_audio) {
                            self.pending_variant = None;
                        }
                    } else if self
                        .pending_variant
                        .as_ref()
                        .is_some_and(|pending| !pending.checking)
                        && let Some(boundary) =
                            first_independent_switch_boundary(&self.primary, &new_actions)
                        && self
                            .pending_variant
                            .as_ref()
                            .is_some_and(|pending| pending.checked_at != Some(boundary))
                    {
                        let change_audio = self
                            .pending_variant
                            .as_ref()
                            .is_some_and(|p| self.changes_audio(p.audio.as_ref()));
                        if self.is_audio_caught_up_for_switch(change_audio)
                            && (!change_audio || boundary.1 == 0)
                        {
                            self.primary.pending_reload = None;
                            self.probe_pending_variant(Some(boundary));
                            return Ok(());
                        }
                    }
                }
                let audio_actions_empty = role == HlsTrackRole::Audio && new_actions.is_empty();
                self.queue.retain(|a| a.role() != Some(role));
                self.queue.extend(new_actions);
                if audio_actions_empty {
                    self.recheck_variant(HlsTrackRole::Audio);
                }
                if role == HlsTrackRole::Primary {
                    self.promote_audio_reload_if_starved();
                }
                Ok(())
            }
            Ok(None) => Ok(()),
            Err(err) => {
                self.queue.retain(|a| a.role() != Some(role));
                Err(err)
            }
        }
    }
}

fn first_independent_switch_boundary(
    track: &HlsTrackState,
    actions: &[Step],
) -> Option<(u64, u32)> {
    for step in actions {
        match step {
            Step::Part {
                msn,
                part,
                independent,
                gap,
                ..
            } => return (*independent && !*gap).then_some((*msn, *part)),
            Step::Segment { msn, .. } => {
                return (!track.has_partial_progress_on(*msn)).then_some((*msn, 0));
            }
            Step::Request(_) => continue,
        }
    }
    None
}

pub(super) fn compute_trailing_msn(media: &MediaPlaylist) -> u64 {
    match media.segments.last() {
        Some(last) => last.sequence.saturating_add(1),
        None => media
            .media_sequence
            .saturating_add(media.skip.as_ref().map_or(0, |s| s.skipped_segments)),
    }
}

fn playlist_contains_part(media: &MediaPlaylist, trailing_msn: u64, msn: u64, part: u32) -> bool {
    if msn == trailing_msn {
        return (part as usize) < media.trailing_parts.len();
    }
    media
        .segments
        .iter()
        .find(|s| s.sequence == msn)
        .is_some_and(|s| (part as usize) < s.parts.len())
}

fn build_reload_plan(
    mode: HlsPullMode,
    track: &HlsTrackState,
    base: &Url,
    media: &MediaPlaylist,
    advanced: bool,
    queued_media_count: usize,
) -> PendingReload {
    let can_block = mode == HlsPullMode::AutoLowLatency
        && !track.blocking_reload_disabled
        && media.server_control.is_some_and(|sc| sc.can_block_reload);
    let has_parts = media.part_inf.is_some()
        || !media.trailing_parts.is_empty()
        || media.segments.iter().any(|s| !s.parts.is_empty())
        || media
            .preload_hints
            .iter()
            .any(|h| h.hint_type == PreloadHintType::Part);

    let blocking_url = if can_block {
        let part_param = has_parts.then_some(media.trailing_parts.len() as u32);
        Some(with_ll_hls_query(
            base,
            compute_trailing_msn(media),
            part_param,
        ))
    } else {
        None
    };

    // Never emit a zero-delay playlist reload when the playlist neither advanced nor queued any
    // media work (protects against servers that ignore `_HLS_msn` or return an unchanged snapshot).
    if !advanced && queued_media_count == 0 {
        return PendingReload::Delayed {
            delay: track.unchanged_backoff_delay(),
            url: blocking_url.unwrap_or_else(|| strip_hls_query(base)),
        };
    }

    if let Some(url) = blocking_url {
        return PendingReload::Immediate(url);
    }

    // RFC 8216 §6.3.4: wait target_duration when playlist advanced, or target_duration / 2 when
    // unchanged (or part_target / (part_target / 2) for non-blocking LL-HLS partial playlists).
    let delay = if advanced {
        track.reload_interval.max(MIN_RELOAD_DELAY)
    } else {
        track.unchanged_backoff_delay()
    };

    PendingReload::Delayed {
        delay,
        url: strip_hls_query(base),
    }
}
