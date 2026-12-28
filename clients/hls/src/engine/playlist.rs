//! Reconcile each playlist window with committed segment and part progress.
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use super::{
    HlsPullEngine, HlsPullMode, HlsTrackRole, HlsTrackState, MIN_RELOAD_DELAY, PendingReload,
    PlaylistProgress, SegmentKey, Step, segments::SegmentPlan, strip_hls_query, with_ll_hls_query,
};
use crate::errors::{HlsClientError, HlsClientResult, PlaylistError};
use hls_formats::{
    playlist::MediaPlaylist,
    types::{KeyMethod, PartialSegment, PreloadHintType},
};
use httpfmp4_client::segmented::reload_duration;
use url::Url;

/// A track owns playlist reconciliation. Only the engine commits its resulting
/// actions and counters, so a candidate can be prepared without modifying playback.
#[derive(Default)]
pub(super) struct TrackPlan {
    pub(super) actions: Vec<Step>,
    skipped_segments: u64,
    skipped_parts: u64,
}

impl HlsPullEngine {
    pub(super) fn schedule_media_playlist(
        &mut self,
        role: HlsTrackRole,
        fetched_url: &Url,
        media: &MediaPlaylist,
        started: Option<Instant>,
    ) -> HlsClientResult<()> {
        let mode = self.mode;
        let ordered = self.require_complete;
        let split = self.audio.is_some();
        let Some(track) = self.track_mut(role) else {
            return Ok(());
        };
        let plan = track.plan_playlist(mode, ordered, split, fetched_url, media, started)?;
        if let Some((epoch, stale)) = track.waiting_for_init.take()
            && plan.actions.is_empty()
            && !track.is_finished()
        {
            if stale + 1 >= super::MAX_STALE_INIT_RELOADS {
                return Err(PlaylistError::MissingRenditionInit {
                    discontinuity: epoch,
                }
                .into());
            }
            track.waiting_for_init = Some((epoch, stale + 1));
        }
        self.queue.retain(|a| a.role() != Some(role));
        self.commit_plan(plan);
        Ok(())
    }

    pub(super) fn commit_plan(&mut self, plan: TrackPlan) {
        self.segments_skipped += plan.skipped_segments;
        self.parts_skipped += plan.skipped_parts;
        if self.queue.is_empty() || plan.actions.is_empty() {
            self.queue.extend(plan.actions);
            return;
        }
        // A pending control request keeps priority but does not disable
        // interleaving of the remaining initialization and media steps.
        let (requests, queued): (VecDeque<_>, VecDeque<_>) = self
            .queue
            .drain(..)
            .partition(|step| matches!(step, Step::Request(_)));
        self.queue.extend(requests);
        self.queue.reserve(queued.len() + plan.actions.len());
        let mut queued = timed_steps(queued).peekable();
        let mut incoming = timed_steps(plan.actions).peekable();
        while let (Some((a, _)), Some((b, _))) = (queued.peek(), incoming.peek()) {
            let next = if a <= b {
                queued.next()
            } else {
                incoming.next()
            };
            self.queue.push_back(next.unwrap().1);
        }
        self.queue
            .extend(queued.chain(incoming).map(|(_, step)| step));
    }
}

/// EXTINF rounding in one discontinuity cannot affect the next. Both
/// initializations precede media at the same position in the new epoch.
fn timed_steps(
    steps: impl IntoIterator<Item = Step>,
) -> impl Iterator<Item = ((u64, Duration, bool), Step)> {
    let mut epoch = None;
    let mut time = Duration::ZERO;
    steps.into_iter().map(move |step| {
        let disc = step
            .discontinuity_sequence()
            .expect("control requests precede media");
        if epoch != Some(disc) {
            epoch = Some(disc);
            time = Duration::ZERO;
        }
        let key = (disc, time, !matches!(step, Step::Init { .. }));
        time = time.saturating_add(Duration::from_secs_f64(step.duration_secs()));
        (key, step)
    })
}

impl HlsTrackState {
    pub(super) fn plan_playlist(
        &mut self,
        mode: HlsPullMode,
        require_complete: bool,
        split: bool,
        fetched_url: &Url,
        media: &MediaPlaylist,
        started: Option<Instant>,
    ) -> HlsClientResult<TrackPlan> {
        let use_ll = mode == HlsPullMode::AutoLowLatency
            && (!media.trailing_parts.is_empty()
                || media.segments.iter().any(|s| !s.parts.is_empty()));
        let too_long = || HlsClientError::InvalidPlaylist(PlaylistError::ReloadOverflow);
        let target = reload_duration(media.target_duration.max(1) as f64).ok_or_else(too_long)?;
        let part =
            reload_duration(media.part_inf.map_or(0.5, |p| p.part_target)).ok_or_else(too_long)?;
        let mut newly_skipped_segments = 0u64;
        let mut newly_skipped_parts = 0u64;
        let cleaned_base = strip_hls_query(fetched_url);
        if self.media_url.is_none() {
            self.media_url = Some(cleaned_base.clone());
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
            let missed_unconsumed = self.initial_sync_done
                && (self
                    .next_expected_msn
                    .is_some_and(|exp| exp < first_present_msn)
                    || self
                        .last_consumed_msn
                        .is_some_and(|last| last.saturating_add(1) < first_present_msn));
            let expects_init = self.latest_observed_map.is_some() || self.demux.requires_init_map();
            let missing_init = expects_init && self.committed_init.is_none() && !has_start_map;
            let ambiguous_discontinuity = self.observed_discontinuity_sequence > media_disc_seq
                || self.committed_init.as_ref().is_some_and(|init| {
                    init.discontinuity_sequence > media_disc_seq
                        || ((init.discontinuity_sequence != self.observed_discontinuity_sequence
                            || init.discontinuity_sequence != media_disc_seq)
                            && !has_pre_disc_start_map)
                });
            let skipped_uncommitted_map =
                self.latest_observed_map
                    .as_ref()
                    .is_some_and(|(obs_msn, obs_init)| {
                        obs_init.discontinuity_sequence == media_disc_seq
                            && (*obs_msn > media.media_sequence
                                || (*obs_msn == media.media_sequence && media.init_map.is_none()))
                            && *obs_msn < first_present_msn
                            && self.committed_init.as_ref() != Some(obs_init)
                            && !first_has_own_map
                    });
            if missed_unconsumed
                || missing_init
                || ambiguous_discontinuity
                || skipped_uncommitted_map
            {
                if self.reloaded_for_skip {
                    return Err(HlsClientError::InvalidPlaylist(
                        PlaylistError::MissingDeltaBase,
                    ));
                }
                self.reloaded_for_skip = true;
                let reload_url = self
                    .media_url
                    .clone()
                    .unwrap_or_else(|| cleaned_base.clone());
                self.pending_reload = Some(PendingReload::Immediate(strip_hls_query(&reload_url)));
                return Ok(TrackPlan::default());
            }
        } else {
            self.reloaded_for_skip = false;
        }

        // Check the complete window once before installing the snapshot.
        // Consumption and switches can then use integer durations directly.
        let valid_parts = |parts: &[PartialSegment]| prefix_duration(parts, parts.len()).is_some();
        if !valid_parts(&media.trailing_parts)
            || media.segments.iter().any(|seg| {
                Duration::try_from_secs_f64(seg.duration).is_err() || !valid_parts(&seg.parts)
            })
        {
            return Err(PlaylistError::MediaDurationOverflow.into());
        }

        // A playlist may change without advancing the last MSN, for example
        // when a tag is added to an initially empty presentation.
        let changed = mode == HlsPullMode::StandardSegments
            && self
                .last_media
                .as_ref()
                .is_none_or(|(_, prev)| prev != media);
        self.last_media = Some((fetched_url.clone(), media.clone()));

        // Bind each segment's effective `#EXT-X-KEY` (method + explicit IV)
        // in playlist order so key rotation never overwrites earlier segments.
        self.segment_keys.retain(|&seq, _| seq >= min_window_msn);
        let mut active_key: Option<SegmentKey> = None;
        for seg in &media.segments {
            for key in &seg.keys {
                active_key = if key.method == KeyMethod::None {
                    None
                } else {
                    Some(SegmentKey {
                        method: key.method.clone(),
                        explicit_iv: key.iv,
                    })
                };
            }
            if let Some(ref key) = active_key {
                self.segment_keys.insert(seg.sequence, key.clone());
            } else {
                self.segment_keys.remove(&seg.sequence);
            }
        }
        for key in &media.trailing_keys {
            active_key = if key.method == KeyMethod::None {
                None
            } else {
                Some(SegmentKey {
                    method: key.method.clone(),
                    explicit_iv: key.iv,
                })
            };
        }
        if let Some(ref key) = active_key {
            self.segment_keys.insert(trailing_msn, key.clone());
        } else {
            self.segment_keys.remove(&trailing_msn);
        }

        let mut new_actions: Vec<Step> = Vec::new();
        self.end_list_seen = media.end_list;
        self.target_duration = media.target_duration.max(1);
        self.reload_interval = if use_ll { part } else { target };

        for seg in &media.segments {
            if !seg.parts.is_empty() {
                let cnt = seg.parts.len() as u32;
                self.known_segment_part_counts.insert(seg.sequence, cnt);
                if self.next_expected_part == Some((seg.sequence, cnt)) {
                    self.mark_segment_consumed(seg.sequence);
                }
            }
        }
        // Detect uncompleted segments or partial segments that slid out of the reloaded
        // playlist window BEFORE pruning retry state!
        if self.initial_sync_done {
            // A whole segment can replace the part that was being retried.
            // Transfer the work before deciding that the part was evicted.
            // A whole MSN below the window is accounted for once via
            // next_expected_part, even when a 404 was already pending.
            self.missing_part_attempts.retain(|&(msn, _), _| {
                msn >= first_present_msn
                    && !media
                        .segments
                        .iter()
                        .any(|s| s.sequence == msn && s.parts.is_empty())
            });
            let mut evicted_parts: Vec<(u64, u32)> = self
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
                self.missing_part_attempts.remove(&(pm, pp));
                self.mark_part_consumed(pm, pp);
                newly_skipped_parts += 1;
                self.skip_media();
            }

            let mut evicted_segs: Vec<u64> = self
                .missing_segment_attempts
                .keys()
                .copied()
                .filter(|&m| !media.segments.iter().any(|s| s.sequence == m))
                .collect();
            evicted_segs.sort_unstable();

            if let Some((pm, pp)) = self.next_expected_part
                && pm < first_present_msn
            {
                // A trailing part list is not proof that the segment ended.
                // A complete list would already have advanced the watermark.
                if require_complete {
                    return Err(HlsClientError::MissingPart { msn: pm, part: pp });
                }
                let remaining = self
                    .known_segment_part_counts
                    .get(&pm)
                    .map_or(1, |cnt| cnt.saturating_sub(pp));
                newly_skipped_parts += u64::from(remaining);
                self.mark_segment_consumed(pm);
                self.skip_media();
            }

            let accounted_floor = match (
                self.last_consumed_msn,
                self.last_consumed_part.map(|(pm, _)| pm),
            ) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
            let gap_start = self.next_expected_msn.map(|exp_msn| match accounted_floor {
                Some(floor) => exp_msn.max(floor.saturating_add(1)),
                None => exp_msn,
            });

            if require_complete {
                let mut earliest_missing = evicted_segs.first().copied();
                if let Some(start) = gap_start
                    && start < first_present_msn
                {
                    let mut accounted_above: Vec<u64> = self
                        .consumed_segments
                        .iter()
                        .copied()
                        .chain(self.consumed_parts.iter().map(|&(pm, _)| pm))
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
                    self.missing_segment_attempts.remove(&m);
                    self.consumed_segments.insert(m);
                    newly_skipped_segments += 1;
                    self.skip_media();
                }
                if let Some(start) = gap_start
                    && start < first_present_msn
                {
                    let mut accounted_above: Vec<u64> = self
                        .consumed_segments
                        .iter()
                        .copied()
                        .chain(self.consumed_parts.iter().map(|&(pm, _)| pm))
                        .filter(|&m| m >= start && m < first_present_msn)
                        .collect();
                    accounted_above.sort_unstable();
                    accounted_above.dedup();
                    let skipped_in_gap =
                        (first_present_msn - start).saturating_sub(accounted_above.len() as u64);
                    if skipped_in_gap > 0 {
                        newly_skipped_segments += skipped_in_gap;
                        self.skip_media();
                    }
                    self.advance_consumed_watermark_to(first_present_msn - 1);
                }
            }
        }

        self.consumed_segments.retain(|&seq| seq >= min_window_msn);
        self.consumed_parts
            .retain(|&(msn, _)| msn >= min_window_msn);
        self.known_segment_part_counts
            .retain(|&seq, _| seq >= min_window_msn);
        self.missing_segment_attempts
            .retain(|&seq, _| seq >= min_window_msn);
        self.missing_part_attempts
            .retain(|&(msn, _), _| msn >= min_window_msn);

        let current_progress = PlaylistProgress {
            trailing_msn,
            trailing_parts_len: media.trailing_parts.len(),
            last_seg_parts_len: media.segments.last().map_or(0, |s| s.parts.len()),
            end_list: media.end_list,
        };
        let advanced = changed || self.last_progress != Some(current_progress);
        self.last_progress = Some(current_progress);

        let mut plan = SegmentPlan::new(fetched_url, media, self, split)?;
        if use_ll {
            plan.schedule_ll_track(self, media, trailing_msn, &mut new_actions)?;
        } else {
            plan.schedule_standard_track(self, media, &mut new_actions)?;
        }
        plan.plan_empty_init(self, &mut new_actions);
        let final_disc_seq = plan.discontinuity_sequence();
        plan.finish_map_tracking(self);
        self.observed_discontinuity_sequence =
            self.observed_discontinuity_sequence.max(final_disc_seq);
        if (!media.segments.is_empty() || !media.trailing_parts.is_empty())
            && new_actions.is_empty()
            && self.active_discontinuity_sequence.is_none()
        {
            self.active_discontinuity_sequence = Some(final_disc_seq);
        }

        let queued_media_count = new_actions.len();
        if !media.segments.is_empty() || !media.trailing_parts.is_empty() || media.end_list {
            self.initial_sync_done = true;
        }

        if media.end_list {
            self.pending_reload = None;
            self.reload_deadline = None;
        } else {
            let base = self.media_url.as_ref().unwrap_or(&cleaned_base);
            self.pending_reload = Some(build_reload_plan(
                mode,
                self,
                base,
                media,
                advanced,
                queued_media_count,
            ));
            if mode == HlsPullMode::StandardSegments
                && let Some(started) = started
                && let Some(PendingReload::Delayed { delay, .. }) = self.pending_reload
            {
                self.reload_deadline = Some(started.checked_add(delay).ok_or_else(too_long)?);
            }
        }
        Ok(TrackPlan {
            actions: new_actions,
            skipped_segments: newly_skipped_segments,
            skipped_parts: newly_skipped_parts,
        })
    }
}

pub(super) fn prefix_duration(parts: &[PartialSegment], count: usize) -> Option<Duration> {
    parts
        .get(..count)?
        .iter()
        .try_fold(Duration::ZERO, |sum, p| {
            sum.checked_add(Duration::try_from_secs_f64(p.duration).ok()?)
        })
}

pub(super) fn parts_at(media: &MediaPlaylist, msn: u64) -> Option<&[PartialSegment]> {
    if let Ok(index) = media.segments.binary_search_by_key(&msn, |s| s.sequence) {
        return Some(&media.segments[index].parts);
    }
    (!media.trailing_parts.is_empty() && compute_trailing_msn(media) == msn)
        .then_some(&media.trailing_parts)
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
