//! Keep a playable rendition until the requested layer has a safe boundary.
use std::time::Duration;

use hls_formats::types::PartialSegment;

use super::{
    HlsAction, HlsPullEngine, HlsPullMode, HlsTrackRole, HlsTrackState, MISSING_RETRY_DELAY,
    MediaPlaylist, PendingReload, Step, Url, playlist::compute_trailing_msn, strip_hls_query,
};

pub(super) struct PendingVariant {
    primary: Url,
    pub(super) audio: Option<Url>,
    pub(super) checking: bool,
    pub(super) checked_at: Option<(u64, u32)>,
}

pub(super) fn current_switch_cursor(track: &HlsTrackState) -> Option<(u64, u32)> {
    let msn = track.next_expected_msn?;
    let part = track
        .next_expected_part
        .filter(|&(part_msn, _)| part_msn == msn)
        .map_or(0, |(_, p)| p);
    Some((msn, part))
}

impl HlsPullEngine {
    pub(super) fn changes_audio(&self, new_audio: Option<&Url>) -> bool {
        let current_audio = self.audio.as_ref().and_then(|t| t.media_url.as_ref());
        current_audio != new_audio
    }

    pub(super) fn audio_switch_target_msn(&self) -> Option<u64> {
        if let Some(msn) = self.primary.next_expected_msn
            && self.primary.has_partial_progress_on(msn)
        {
            return Some(msn);
        }
        self.primary.last_consumed_msn
    }

    pub(super) fn audio_hold_limit(&self) -> Option<u64> {
        let pending = self.pending_variant.as_ref()?;
        if !self.changes_audio(pending.audio.as_ref()) {
            return None;
        }
        self.audio_switch_target_msn()
    }

    pub(super) fn is_audio_caught_up_for_switch(&self, change_audio: bool) -> bool {
        if !change_audio {
            return true;
        }
        let Some(audio) = &self.audio else {
            return true;
        };
        let Some(target_msn) = self.audio_switch_target_msn() else {
            return true;
        };
        audio.is_segment_fully_consumed(target_msn) || audio.has_exhausted_endlist()
    }

    fn should_stage_variant_switch(&self, change_audio: bool) -> bool {
        if !self.require_complete {
            return false;
        }
        if self.primary.has_exhausted_endlist() {
            return change_audio
                && self
                    .audio
                    .as_ref()
                    .is_some_and(|a| !a.has_exhausted_endlist());
        }
        self.primary.has_consumed_or_partial_media()
            || (change_audio
                && self
                    .audio
                    .as_ref()
                    .is_some_and(HlsTrackState::has_consumed_or_partial_media))
    }

    /// Select a master-playlist variant without invalidating shared audio or
    /// abandoning a dependency chain in ordered mode.
    pub fn set_preferred_layer(&mut self, layer: Option<String>) -> bool {
        if self.preferred_layer == layer {
            return false;
        }
        self.preferred_layer = layer;
        let (Some(master), Some(master_url)) = (&self.master, &self.master_url) else {
            return false;
        };
        let Ok((primary, audio)) = self.resolve_master_targets(master_url, master) else {
            return false;
        };

        let cancelled = self.pending_variant.take().is_some();
        let change_audio = self.changes_audio(audio.as_ref());
        let switched = self.primary.media_url.as_ref() != Some(&primary);
        if !switched && !change_audio {
            if cancelled {
                self.reschedule_or_reload_primary();
                self.reschedule_audio_if_needed();
                self.promote_audio_reload_if_starved();
            }
            return cancelled;
        }

        if self.should_stage_variant_switch(change_audio) {
            let target_msn = self.audio_switch_target_msn();
            if change_audio && let Some(limit) = target_msn {
                self.queue.retain(|step| {
                    step.role() != Some(HlsTrackRole::Audio)
                        || step.msn().is_none_or(|msn| msn <= limit)
                });
            }
            if self.primary.has_exhausted_endlist() {
                self.pending_variant = Some(PendingVariant {
                    primary,
                    audio,
                    checking: false,
                    checked_at: None,
                });
                self.ensure_audio_catchup_scheduled();
                self.promote_audio_reload_if_starved();
                return true;
            }
            let audio_ready = self.is_audio_caught_up_for_switch(change_audio);
            let primary_mid_seg_audio_change = change_audio
                && self
                    .primary
                    .next_expected_msn
                    .is_some_and(|msn| self.primary.has_partial_progress_on(msn))
                && self.queue.iter().any(|step| {
                    step.role() == Some(HlsTrackRole::Primary)
                        && step.msn() == self.primary.next_expected_msn
                });
            if audio_ready && !primary_mid_seg_audio_change {
                let checked_at = current_switch_cursor(&self.primary);
                self.pending_variant = Some(PendingVariant {
                    primary: primary.clone(),
                    audio,
                    checking: true,
                    checked_at,
                });
                self.request_primary(primary);
            } else {
                self.queue.retain(|step| {
                    if step.role() != Some(HlsTrackRole::Primary) {
                        return true;
                    }
                    primary_mid_seg_audio_change
                        && (step.msn().is_none() || step.msn() == target_msn)
                });
                self.pending_variant = Some(PendingVariant {
                    primary,
                    audio,
                    checking: false,
                    checked_at: None,
                });
                self.ensure_audio_catchup_scheduled();
                self.promote_audio_reload_if_starved();
            }
            return true;
        }

        if switched || cancelled {
            self.request_primary(primary.clone());
        }
        if switched {
            self.primary.switch_variant(primary);
        }
        self.switch_audio(audio) || switched || cancelled
    }

    fn request_primary(&mut self, url: Url) {
        self.primary.pending_reload = None;
        self.queue
            .retain(|a| a.role() != Some(HlsTrackRole::Primary));
        self.enqueue_front(HlsAction::FetchPlaylist {
            role: HlsTrackRole::Primary,
            url,
        });
        self.promote_audio_reload_if_starved();
    }

    pub(super) fn probe_pending_variant(&mut self, boundary: Option<(u64, u32)>) {
        let Some(url) = self.pending_variant.as_mut().map(|pending| {
            pending.checking = true;
            pending.checked_at = boundary;
            pending.primary.clone()
        }) else {
            return;
        };
        self.request_primary(url);
    }

    pub(super) fn reschedule_or_reload_primary(&mut self) {
        if let Some((saved_url, saved_media)) = self.primary.last_media.clone()
            && self
                .schedule_media_playlist(HlsTrackRole::Primary, &saved_url, &saved_media)
                .is_ok()
            && self
                .queue
                .iter()
                .any(|step| step.role() == Some(HlsTrackRole::Primary))
        {
            return;
        }
        if !self.primary.has_exhausted_endlist()
            && let Some(current) = self.primary.media_url.clone()
        {
            self.request_primary(strip_hls_query(&current));
        }
    }

    fn reschedule_audio_if_needed(&mut self) {
        if self
            .queue
            .iter()
            .any(|step| step.role() == Some(HlsTrackRole::Audio))
        {
            return;
        }
        if let Some((saved_url, saved_media)) =
            self.audio.as_ref().and_then(|a| a.last_media.clone())
        {
            let _ = self.schedule_media_playlist(HlsTrackRole::Audio, &saved_url, &saved_media);
        }
    }

    pub(super) fn ensure_audio_catchup_scheduled(&mut self) {
        if self
            .queue
            .iter()
            .any(|step| step.role() == Some(HlsTrackRole::Audio))
        {
            return;
        }
        if let Some((saved_url, saved_media)) =
            self.audio.as_ref().and_then(|a| a.last_media.clone())
            && self
                .schedule_media_playlist(HlsTrackRole::Audio, &saved_url, &saved_media)
                .is_ok()
            && self
                .queue
                .iter()
                .any(|step| step.role() == Some(HlsTrackRole::Audio))
        {
            return;
        }
        if let Some(audio) = &mut self.audio
            && !audio.is_finished()
        {
            let action = match audio.pending_reload.take() {
                Some(PendingReload::Immediate(url)) => HlsAction::FetchPlaylist {
                    role: HlsTrackRole::Audio,
                    url,
                },
                Some(PendingReload::Delayed { delay, url }) => HlsAction::WaitThenReload {
                    role: HlsTrackRole::Audio,
                    delay,
                    url,
                },
                None => {
                    let Some(base) = audio.media_url.clone() else {
                        return;
                    };
                    let delay = if audio.has_pending_retry() {
                        MISSING_RETRY_DELAY
                    } else {
                        audio.unchanged_backoff_delay()
                    };
                    HlsAction::WaitThenReload {
                        role: HlsTrackRole::Audio,
                        delay,
                        url: strip_hls_query(&base),
                    }
                }
            };
            self.enqueue_back(action);
        }
    }

    pub(super) fn promote_audio_reload_if_starved(&mut self) {
        let Some(audio) = &self.audio else {
            return;
        };
        if audio.pending_reload.is_none() || audio.is_finished() {
            return;
        }
        if self
            .queue
            .iter()
            .any(|step| step.role() == Some(HlsTrackRole::Audio))
        {
            return;
        }
        if !self
            .queue
            .iter()
            .any(|step| step.role() == Some(HlsTrackRole::Primary))
        {
            return;
        }
        if let Some(pending) = &self.pending_variant {
            let change_audio = self.changes_audio(pending.audio.as_ref());
            if change_audio && self.is_audio_caught_up_for_switch(true) {
                return;
            }
        }
        let audio_behind = match (self.primary.last_consumed_msn, audio.last_consumed_msn) {
            (Some(p_msn), Some(a_msn)) => a_msn <= p_msn,
            (Some(_), None) => true,
            _ => {
                self.primary.has_consumed_or_partial_media()
                    && !audio.has_consumed_or_partial_media()
            }
        };
        let checking_variant = self.pending_variant.as_ref().is_some_and(|p| p.checking);
        if !audio_behind && !checking_variant {
            return;
        }
        let Some(reload) = self.audio.as_mut().and_then(|a| a.pending_reload.take()) else {
            return;
        };
        let action = match reload {
            PendingReload::Immediate(url) => HlsAction::FetchPlaylist {
                role: HlsTrackRole::Audio,
                url,
            },
            PendingReload::Delayed { delay, url } => HlsAction::WaitThenReload {
                role: HlsTrackRole::Audio,
                delay,
                url,
            },
        };
        if !checking_variant {
            self.enqueue_front(action);
        } else {
            self.enqueue_back(action);
        }
    }

    /// Called after a media response from an active track has committed.
    pub(super) fn recheck_variant(&mut self, _role: HlsTrackRole) {
        if self.pending_variant.is_none() {
            return;
        }
        let pending_audio = self.pending_variant.as_ref().and_then(|p| p.audio.clone());
        let change_audio = self.changes_audio(pending_audio.as_ref());
        if self.primary.has_exhausted_endlist() {
            if self.is_audio_caught_up_for_switch(change_audio) {
                self.pending_variant = None;
            } else {
                self.ensure_audio_catchup_scheduled();
                self.promote_audio_reload_if_starved();
            }
            return;
        }
        if !self.is_audio_caught_up_for_switch(change_audio) {
            self.ensure_audio_catchup_scheduled();
            self.promote_audio_reload_if_starved();
            return;
        }
        if change_audio
            && let Some(msn) = self.primary.next_expected_msn
            && self.primary.has_partial_progress_on(msn)
            && self
                .queue
                .iter()
                .any(|step| step.role() == Some(HlsTrackRole::Primary) && step.msn() == Some(msn))
        {
            return;
        }
        let cursor = current_switch_cursor(&self.primary);
        if self
            .pending_variant
            .as_ref()
            .is_some_and(|pending| !pending.checking && pending.checked_at != cursor)
        {
            self.probe_pending_variant(cursor);
        }
    }

    pub(super) fn accept_variant(&mut self, media: &MediaPlaylist) -> bool {
        let Some(pending_audio) = self
            .pending_variant
            .as_ref()
            .filter(|p| p.checking)
            .map(|p| p.audio.clone())
        else {
            return true;
        };
        let change_audio = self.changes_audio(pending_audio.as_ref());
        if !self.is_audio_caught_up_for_switch(change_audio) {
            if let Some(pending) = &mut self.pending_variant {
                pending.checking = false;
                pending.checked_at = None;
            }
            self.ensure_audio_catchup_scheduled();
            self.promote_audio_reload_if_starved();
            return false;
        }
        let Some(boundary) = switch_boundary(self.mode, &self.primary, media, change_audio) else {
            if candidate_ended_before_cursor(&self.primary, media) {
                self.pending_variant = None;
            } else if let Some(pending) = &mut self.pending_variant {
                pending.checking = false;
                if !candidate_has_reached_cursor(self.mode, &self.primary, media) {
                    pending.checked_at = None;
                }
            }
            self.reschedule_or_reload_primary();
            self.promote_audio_reload_if_starved();
            return false;
        };

        if let SwitchBoundary::AfterSegment(msn) = boundary {
            self.primary.mark_segment_consumed(msn);
            if change_audio && !self.is_audio_caught_up_for_switch(true) {
                if let Some(pending) = &mut self.pending_variant {
                    pending.checking = false;
                    pending.checked_at = None;
                }
                self.ensure_audio_catchup_scheduled();
                self.promote_audio_reload_if_starved();
                return false;
            }
        }
        let pending = self.pending_variant.take().expect("checked variant");
        self.primary.switch_variant(pending.primary);
        self.switch_audio(pending.audio);
        true
    }

    fn switch_audio(&mut self, new_audio: Option<Url>) -> bool {
        let mut switched = false;
        match new_audio {
            Some(audio_url) => {
                let needs_fetch = self
                    .audio
                    .as_ref()
                    .and_then(|a| a.media_url.as_ref())
                    .is_none_or(|cur| cur != &audio_url);
                if needs_fetch {
                    let sync_from_primary = self.audio.is_none() && self.primary.initial_sync_done;
                    let primary_last_msn = self.primary.last_consumed_msn;
                    let primary_next_msn = self.primary.next_expected_msn;
                    let primary_last_part = self.primary.last_consumed_part;
                    let primary_next_part = self.primary.next_expected_part;
                    let primary_partial = self.primary.partial;
                    let audio_track = self.audio.get_or_insert_with(|| {
                        let mut track =
                            HlsTrackState::new(HlsTrackRole::Audio, self.demux_config.clone());
                        if sync_from_primary {
                            track.initial_sync_done = true;
                            track.last_consumed_msn = primary_last_msn
                                .or_else(|| primary_next_msn.and_then(|msn| msn.checked_sub(1)));
                            track.next_expected_msn = primary_next_msn;
                            track.last_consumed_part = primary_last_part.or_else(|| {
                                primary_next_part.and_then(|(msn, part)| {
                                    if part > 0 {
                                        Some((msn, part - 1))
                                    } else {
                                        msn.checked_sub(1).map(|prev| (prev, u32::MAX))
                                    }
                                })
                            });
                            track.next_expected_part = primary_next_part;
                            track.partial = primary_partial;
                        }
                        track
                    });
                    audio_track.switch_variant(audio_url.clone());
                    self.queue.retain(|a| a.role() != Some(HlsTrackRole::Audio));
                    self.enqueue_back(HlsAction::FetchPlaylist {
                        role: HlsTrackRole::Audio,
                        url: audio_url,
                    });
                    switched = true;
                } else if self
                    .audio
                    .as_ref()
                    .is_some_and(|a| a.committed_init.is_none() && a.last_media.is_some())
                {
                    let has_audio_media_without_init = !self.queue.iter().any(|step| {
                        matches!(
                            step,
                            Step::Request(HlsAction::FetchInit {
                                role: HlsTrackRole::Audio,
                                ..
                            })
                        )
                    }) && self.queue.iter().any(|step| {
                        matches!(
                            step,
                            Step::Request(HlsAction::FetchSegment {
                                role: HlsTrackRole::Audio,
                                ..
                            }) | Step::Segment {
                                role: HlsTrackRole::Audio,
                                ..
                            } | Step::Part {
                                role: HlsTrackRole::Audio,
                                ..
                            }
                        )
                    });
                    if has_audio_media_without_init
                        && let Some((saved_url, saved_media)) =
                            self.audio.as_ref().and_then(|a| a.last_media.clone())
                    {
                        let _ = self.schedule_media_playlist(
                            HlsTrackRole::Audio,
                            &saved_url,
                            &saved_media,
                        );
                    }
                }
            }
            None if self.audio.is_some() => {
                if let Some(old_audio) = self.audio.take() {
                    let audio_max_msn = old_audio
                        .partial
                        .map(|(m, _, _)| m)
                        .into_iter()
                        .chain(old_audio.last_consumed_msn)
                        .max();
                    if let Some(max_msn) = audio_max_msn
                        && self
                            .primary
                            .next_expected_msn
                            .is_none_or(|next_p| max_msn >= next_p)
                        && let Some((disc, prog)) = old_audio
                            .partial
                            .map(|(_, d, p)| (d, p))
                            .or(old_audio.audio_watermark)
                    {
                        self.primary.audio_floor = Some((max_msn, disc, prog));
                    }
                }
                self.queue.retain(|a| a.role() != Some(HlsTrackRole::Audio));
                switched = true;
            }
            None => {}
        }

        switched
    }
}

enum SwitchBoundary {
    AtCursor,
    AfterSegment(u64),
}

/// Decide before mutating either track. The same part index in two renditions
/// need not represent the same position in the segment.
fn switch_boundary(
    mode: HlsPullMode,
    track: &HlsTrackState,
    candidate: &MediaPlaylist,
    change_audio: bool,
) -> Option<SwitchBoundary> {
    let msn = track.next_expected_msn?;
    let part = track
        .next_expected_part
        .filter(|&(part_msn, _)| part_msn == msn)
        .map_or(0, |(_, p)| p as usize);
    if part == 0 && !track.has_partial_progress_on(msn) {
        return can_switch_at_msn_start(mode, track, candidate, msn)
            .then_some(SwitchBoundary::AtCursor);
    }
    if part == 0 {
        return None;
    }

    let (_, current) = track.last_media.as_ref()?;
    let active_parts = parts_at(current, msn)?;
    let target_parts = parts_at(candidate, msn)?;
    let elapsed = prefix_duration(active_parts, part)?;
    if elapsed != prefix_duration(target_parts, part)? {
        return None;
    }
    if let Some(next) = target_parts.get(part) {
        // A newly selected audio rendition might only offer whole segments.
        // It cannot resume a partially delivered muxed audio segment by index.
        return (!change_audio && next.independent && !next.gap)
            .then_some(SwitchBoundary::AtCursor);
    }

    // The current playlist can still show a trailing, open segment when the
    // candidate already advertises the next one. Require the entire published
    // prefix and the candidate's EXTINF to agree before committing that roll.
    let closed = candidate.segments.iter().find(|s| s.sequence == msn)?;
    let duration = Duration::try_from_secs_f64(closed.duration).ok()?;
    // The writer rounds PART and EXTINF independently to six decimal places.
    if active_parts.len() != part || elapsed.abs_diff(duration) > Duration::from_micros(1) {
        return None;
    }
    can_switch_at_msn_start(mode, track, candidate, msn.checked_add(1)?)
        .then_some(SwitchBoundary::AfterSegment(msn))
}

fn can_switch_at_msn_start(
    mode: HlsPullMode,
    track: &HlsTrackState,
    candidate: &MediaPlaylist,
    msn: u64,
) -> bool {
    let trailing_msn = compute_trailing_msn(candidate);
    let first_present_msn = candidate
        .segments
        .first()
        .map_or(trailing_msn, |s| s.sequence);
    if first_present_msn > msn {
        return false;
    }
    let candidate_has_parts = !candidate.trailing_parts.is_empty()
        || candidate.segments.iter().any(|s| !s.parts.is_empty())
        || candidate.part_inf.is_some();
    let use_ll =
        mode == HlsPullMode::AutoLowLatency && (track.uses_ll_parts() || candidate_has_parts);
    if use_ll {
        return is_msn_start_independent(candidate, msn);
    }
    if candidate.segments.iter().any(|s| s.sequence == msn) {
        return is_msn_start_independent(candidate, msn);
    }
    if candidate.end_list {
        return false;
    }
    let primary_already_has_msn = track
        .last_media
        .as_ref()
        .is_some_and(|(_, m)| m.segments.iter().any(|s| s.sequence == msn));
    !primary_already_has_msn && trailing_msn == msn
}

fn candidate_ended_before_cursor(track: &HlsTrackState, candidate: &MediaPlaylist) -> bool {
    if !candidate.end_list {
        return false;
    }
    let Some((msn, part)) = current_switch_cursor(track) else {
        return false;
    };
    if !candidate.trailing_parts.is_empty() {
        let trailing_msn = compute_trailing_msn(candidate);
        let last_part = (candidate.trailing_parts.len() - 1) as u32;
        return (trailing_msn, last_part) < (msn, part);
    }
    let Some(last_seg) = candidate.segments.last() else {
        return true;
    };
    if last_seg.parts.is_empty() {
        last_seg.sequence < msn || (last_seg.sequence == msn && part > 0)
    } else {
        let last_part = (last_seg.parts.len() - 1) as u32;
        (last_seg.sequence, last_part) < (msn, part)
    }
}

fn candidate_has_reached_cursor(
    mode: HlsPullMode,
    track: &HlsTrackState,
    candidate: &MediaPlaylist,
) -> bool {
    let Some((msn, part)) = current_switch_cursor(track) else {
        return false;
    };
    let trailing_msn = compute_trailing_msn(candidate);
    let first_present_msn = candidate
        .segments
        .first()
        .map_or(trailing_msn, |s| s.sequence);
    if first_present_msn > msn || trailing_msn > msn {
        return true;
    }
    let candidate_has_parts = !candidate.trailing_parts.is_empty()
        || candidate.segments.iter().any(|s| !s.parts.is_empty())
        || candidate.part_inf.is_some();
    let use_ll =
        mode == HlsPullMode::AutoLowLatency && (track.uses_ll_parts() || candidate_has_parts);
    if use_ll {
        parts_at(candidate, msn).is_some_and(|parts| {
            if parts.is_empty() {
                part == 0
            } else {
                (part as usize) < parts.len()
            }
        })
    } else {
        candidate.segments.iter().any(|s| s.sequence >= msn)
    }
}

fn prefix_duration(parts: &[PartialSegment], count: usize) -> Option<Duration> {
    parts
        .get(..count)?
        .iter()
        .try_fold(Duration::ZERO, |sum, p| {
            sum.checked_add(Duration::try_from_secs_f64(p.duration).ok()?)
        })
}

fn parts_at(media: &MediaPlaylist, msn: u64) -> Option<&[PartialSegment]> {
    if let Some(seg) = media.segments.iter().find(|seg| seg.sequence == msn) {
        return Some(&seg.parts);
    }
    (!media.trailing_parts.is_empty() && compute_trailing_msn(media) == msn)
        .then_some(&media.trailing_parts)
}

fn is_msn_start_independent(media: &MediaPlaylist, msn: u64) -> bool {
    parts_at(media, msn).is_some_and(|parts| {
        parts
            .first()
            .is_none_or(|part| part.independent && !part.gap)
    })
}
