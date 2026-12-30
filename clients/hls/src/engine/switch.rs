//! Probing a candidate never consumes or truncates either active queue.
//! Only a complete, playable set of candidate tracks can replace them.
use std::time::{Duration, Instant};

use super::{
    HlsAction, HlsPullEngine, HlsPullMode, HlsTrackRole, HlsTrackState, ManifestCodecs,
    MasterTargets, MediaPlaylist, SampleProgress, Step, Url,
    playlist::{TrackPlan, compute_trailing_msn, parts_at, prefix_duration},
    strip_hls_query,
};
use crate::errors::HlsClientResult;

pub(super) struct PendingVariant {
    preference: Option<String>,
    primary: Url,
    audio: Option<Url>,
    codecs: ManifestCodecs,
    subtitles: Option<super::selection::SubtitleRendition>,
    phase: Phase,
}

enum Phase {
    Ready,
    Deferred(Option<(u64, u32)>),
    Primary,
    Audio(Box<PreparedTrack>),
}

struct PreparedTrack {
    track: HlsTrackState,
    plan: TrackPlan,
}

fn current_switch_cursor(track: &HlsTrackState) -> Option<(u64, u32)> {
    let msn = track.next_expected_msn?;
    let part = track
        .next_expected_part
        .filter(|&(part_msn, _)| part_msn == msn)
        .map_or(0, |(_, p)| p);
    Some((msn, part))
}

impl HlsPullEngine {
    fn changes_audio(&self, new_audio: Option<&Url>) -> bool {
        self.audio.as_ref().and_then(|t| t.media_url.as_ref()) != new_audio
    }

    /// Replacement or cancellation drops only the candidate. The active
    /// rendition still owns its retry, init, reload and remaining media.
    pub fn set_preferred_layer(&mut self, layer: Option<String>) -> bool {
        if self
            .pending_variant
            .as_ref()
            .is_some_and(|p| p.preference == layer)
        {
            return false;
        }
        if self.preferred_layer == layer {
            return self.pending_variant.take().is_some();
        }
        let (Some(master), Some(master_url)) = (&self.master, &self.master_url) else {
            self.preferred_layer = layer;
            return false;
        };
        let MasterTargets {
            primary,
            audio,
            codecs,
            subtitles,
        } = match self.resolve_master_targets(layer.as_deref(), master_url, master) {
            Ok(targets) => targets,
            Err(error) => {
                self.layer_failures.record("hls.resolve", &error);
                return false;
            }
        };
        if self.primary.media_url.as_ref() == Some(&primary)
            && self.primary.codecs == codecs
            && !self.changes_audio(audio.as_ref())
        {
            self.preferred_layer = layer;
            self.commit_subtitles(subtitles);
            return self.pending_variant.take().is_some();
        }
        self.pending_variant = Some(PendingVariant {
            preference: layer,
            primary,
            audio,
            codecs,
            subtitles,
            phase: Phase::Ready,
        });
        true
    }

    /// An interrupted active reload still belongs to its track. A probe
    /// belongs to the pending selection and is resumed or cancelled with it.
    pub(crate) fn interrupt_manifest(&mut self, role: HlsTrackRole, url: Url) {
        if !self.is_variant_probe(role) {
            self.enqueue_front(HlsAction::FetchPlaylist { role, url });
        }
    }

    pub(crate) fn is_variant_probe(&self, role: HlsTrackRole) -> bool {
        matches!(
            (self.pending_variant.as_ref().map(|p| &p.phase), role),
            (Some(Phase::Primary), HlsTrackRole::Primary)
                | (Some(Phase::Audio(_)), HlsTrackRole::Audio)
        )
    }

    /// An absent optional rendition cannot invalidate the active queue.
    /// Keep ordinary failures of the active playlist visible to the caller.
    pub(crate) fn abandon_variant_probe(&mut self, role: HlsTrackRole) -> bool {
        if !self.is_variant_probe(role) {
            return false;
        }
        self.pending_variant = None;
        true
    }

    /// Only the action pump can start a probe or advance the lagging track.
    /// Exhausting the last audio snapshot must yield a real reload to the driver.
    pub(super) fn next_switch_step(&mut self) -> Option<Step> {
        let pending = self.pending_variant.as_ref()?;
        if let Phase::Audio(_) = pending.phase {
            return Some(Step::Request(HlsAction::FetchPlaylist {
                role: HlsTrackRole::Audio,
                url: pending.audio.clone()?,
            }));
        }
        let cursor = current_switch_cursor(&self.primary);
        if matches!(pending.phase, Phase::Deferred(checked) if checked == cursor) {
            return None;
        }
        if self.require_complete && !matches!(pending.phase, Phase::Primary) {
            if self.primary.has_exhausted_endlist() {
                self.pending_variant = None;
                return None;
            }
            if self.changes_audio(pending.audio.as_ref()) {
                let partial = self
                    .primary
                    .next_expected_msn
                    .filter(|&m| self.primary.has_partial_progress_on(m));
                if let Some(msn) = partial
                    && self
                        .queue
                        .iter()
                        .any(|s| s.role() == Some(HlsTrackRole::Primary) && s.msn() == Some(msn))
                {
                    return None;
                }
                if self.primary.has_consumed_or_partial_media()
                    && let Some(audio) = &mut self.audio
                    && audio.playback.trails(&self.primary.playback)
                    && !audio.has_exhausted_endlist()
                {
                    let Some(index) = self
                        .queue
                        .iter()
                        .position(|s| s.role() == Some(HlsTrackRole::Audio))
                    else {
                        return audio.take_reload().map(Step::Request);
                    };
                    // EXTINF rounding cannot justify draining the next epoch
                    // before the new primary has even been selected.
                    let next_epoch = self.queue[index].discontinuity_sequence();
                    if next_epoch
                        .zip(self.primary.active_discontinuity_sequence)
                        .is_none_or(|(next, current)| next <= current)
                    {
                        return self.queue.remove(index);
                    }
                }
            }
        }
        let pending = self.pending_variant.as_mut()?;
        pending.phase = Phase::Primary;
        Some(Step::Request(HlsAction::FetchPlaylist {
            role: HlsTrackRole::Primary,
            url: pending.primary.clone(),
        }))
    }

    pub(super) fn promote_audio_reload_if_starved(&mut self) {
        let Some(audio) = &mut self.audio else { return };
        if audio.pending_reload.is_none()
            || self.queue.is_empty()
            || self
                .queue
                .iter()
                .any(|s| s.role() == Some(HlsTrackRole::Audio))
        {
            return;
        }
        if self.primary.has_consumed_or_partial_media()
            && !self.primary.playback.trails(&audio.playback)
            && let Some(action) = audio.take_reload()
        {
            self.enqueue_front(action);
        }
    }

    fn reject_candidate(&mut self, mut pending: PendingVariant, ended: bool) {
        if !ended {
            // Keep the cursor even for a temporarily lagging candidate. Only
            // a newly committed boundary may trigger another probe.
            pending.phase = Phase::Deferred(current_switch_cursor(&self.primary));
            self.pending_variant = Some(pending);
        }
        if !self
            .queue
            .iter()
            .any(|s| s.role() == Some(HlsTrackRole::Primary))
            && !self.primary.has_exhausted_endlist()
            && self.primary.pending_reload.is_none()
            && let Some(url) = &self.primary.media_url
        {
            self.enqueue_front(HlsAction::FetchPlaylist {
                role: HlsTrackRole::Primary,
                url: strip_hls_query(url),
            });
        }
    }

    pub(super) fn stage_candidate(
        &mut self,
        role: HlsTrackRole,
        fetched_url: &Url,
        media: &MediaPlaylist,
        started: Option<Instant>,
    ) -> HlsClientResult<()> {
        let mut pending = self.pending_variant.take().expect("active probe");
        let change_audio = self.changes_audio(pending.audio.as_ref());
        let (primary, audio) = match role {
            HlsTrackRole::Primary => {
                let needs_independent = self.primary.may_have_video();
                let boundary = if self.require_complete
                    && self.primary.can_resume_rendition(&pending.primary)
                {
                    let Some(boundary) = switch_boundary(
                        self.mode,
                        &self.primary,
                        media,
                        change_audio,
                        needs_independent,
                    ) else {
                        self.reject_candidate(
                            pending,
                            candidate_ended_before_cursor(&self.primary, media),
                        );
                        return Ok(());
                    };
                    boundary
                } else {
                    SwitchBoundary::AtCursor
                };
                let mut track =
                    self.prepare_track(role, pending.primary.clone(), &self.primary, media);
                track.codecs = pending.codecs;
                track.demux.set_manifest_codecs(track.codecs);
                if let SwitchBoundary::AfterSegment(msn) = boundary {
                    track.mark_segment_consumed(msn);
                }
                if pending.audio.is_none()
                    && let Some(old_audio) = &self.audio
                {
                    track.merge_audio_progress(old_audio);
                }
                let plan = track.plan_playlist(
                    self.mode,
                    self.require_complete,
                    pending.audio.is_some(),
                    fetched_url,
                    media,
                    started,
                )?;
                if track.reloaded_for_skip
                    || (self.require_complete
                        && plan
                            .actions
                            .iter()
                            .find(|s| s.msn().is_some())
                            .is_some_and(|s| {
                                matches!(
                                    s,
                                    Step::Part { gap: true, .. } | Step::Segment { gap: true, .. }
                                )
                            }))
                {
                    self.reject_candidate(pending, false);
                    return Ok(());
                }
                let primary = PreparedTrack { track, plan };
                if change_audio && pending.audio.is_some() {
                    pending.phase = Phase::Audio(Box::new(primary));
                    self.pending_variant = Some(pending);
                    return Ok(());
                }
                (primary, None)
            }
            HlsTrackRole::Audio => {
                let Phase::Audio(primary) = std::mem::replace(&mut pending.phase, Phase::Ready)
                else {
                    unreachable!("audio follows a prepared primary")
                };
                let source = self.audio.as_ref().unwrap_or(if self.require_complete {
                    &primary.track
                } else {
                    &self.primary
                });
                if self.require_complete
                    && source.has_consumed_or_partial_media()
                    && let Some((msn, part)) = current_switch_cursor(source)
                    && !can_switch_at_msn_start(self.mode, false, media, msn)
                {
                    let primary_msn = current_switch_cursor(&primary.track).map(|(m, _)| m);
                    let audio_caught_up = part == 0
                        && !source.has_partial_progress_on(msn)
                        && (!media.segments.is_empty() || media.skip.is_some())
                        && media.trailing_parts.is_empty()
                        && compute_trailing_msn(media) == msn
                        && primary_msn.is_some_and(|p_msn| {
                            if media.end_list {
                                msn > p_msn
                                    && !primary
                                        .plan
                                        .actions
                                        .iter()
                                        .any(|s| s.msn().is_some_and(|m| m >= msn))
                            } else {
                                msn >= p_msn
                            }
                        });
                    if !audio_caught_up {
                        self.reject_candidate(
                            pending,
                            candidate_ended_before_cursor(source, media),
                        );
                        return Ok(());
                    }
                }
                let mut track = self.prepare_track(
                    role,
                    pending.audio.clone().expect("new rendition"),
                    source,
                    media,
                );
                let plan = track.plan_playlist(
                    self.mode,
                    self.require_complete,
                    pending.audio.is_some(),
                    fetched_url,
                    media,
                    started,
                )?;
                if track.reloaded_for_skip
                    || (self.require_complete
                        && plan
                            .actions
                            .iter()
                            .find(|s| s.msn().is_some())
                            .is_some_and(|s| {
                                matches!(
                                    s,
                                    Step::Part { gap: true, .. } | Step::Segment { gap: true, .. }
                                )
                            }))
                {
                    self.reject_candidate(pending, false);
                    return Ok(());
                }
                (*primary, Some(PreparedTrack { track, plan }))
            }
        };
        self.preferred_layer = pending.preference;
        self.commit_variant(primary, change_audio, audio);
        self.commit_subtitles(pending.subtitles);
        Ok(())
    }

    fn prepare_track(
        &self,
        role: HlsTrackRole,
        url: Url,
        source: &HlsTrackState,
        media: &MediaPlaylist,
    ) -> HlsTrackState {
        let resume = source.can_resume_rendition(&url);
        let mut track = HlsTrackState::new(role, self.purpose.hls_demux(self.demux_config.clone()));
        track.media_url = Some(url);
        track.active_discontinuity_sequence = source.active_discontinuity_sequence.or_else(|| {
            source
                .committed_init
                .as_ref()
                .map(|init| init.discontinuity_sequence)
        });
        let video = source.may_have_video();
        track.awaiting_independent_part = video;
        track.awaiting_video_keyframe = video;
        if resume {
            track.initial_sync_done = true;
            track.last_consumed_msn = source.last_consumed_msn;
            track.next_expected_msn = source.next_expected_msn;
            track.last_consumed_part = source.last_consumed_part;
            track.next_expected_part = source.next_expected_part;
            track.playback = source.playback;
            track.progress = source.progress;
            if role == HlsTrackRole::Audio
                && let Some(progress) = &mut track.progress
            {
                progress.samples = progress.samples.audio_only();
            } else if role == HlsTrackRole::Primary
                && video
                && let Some(progress) = &mut track.progress
            {
                progress.samples.begin_video_switch();
            }
            if !self.require_complete || role == HlsTrackRole::Audio {
                track.remap_partial_cursor(source, media);
            }
        }
        track
    }

    fn commit_variant(
        &mut self,
        primary: PreparedTrack,
        change_audio: bool,
        audio: Option<PreparedTrack>,
    ) {
        self.queue
            .retain(|step| !change_audio && step.role() == Some(HlsTrackRole::Audio));
        let previous = std::mem::replace(&mut self.primary, primary.track);
        self.primary.inherit_demux(previous);
        self.commit_plan(primary.plan);
        if change_audio {
            self.audio = audio.map(|mut audio| {
                if let Some(old) = self.audio.take() {
                    audio.track.inherit_demux(old);
                }
                self.commit_plan(audio.plan);
                audio.track
            });
        }
        self.promote_audio_reload_if_starved();
    }
}

impl HlsTrackState {
    /// Progress through a parameter-only prefix is local to its rendition.
    /// Until the first sample, start the target at its own playlist boundary.
    fn can_resume_rendition(&self, target: &Url) -> bool {
        self.has_consumed_or_partial_media()
            && (self.media_url.as_ref() == Some(target)
                || !self.demux.is_mpegts()
                || self
                    .progress
                    .and_then(|p| p.samples.max_timestamp())
                    .is_some())
    }

    fn inherit_demux(&mut self, mut old: Self) {
        std::mem::swap(&mut self.demux, &mut old.demux);
        if self.codecs != old.codecs {
            // Retain counters but never reuse an init bound to a different CODECS declaration.
            self.demux.adopt(old.demux);
        }
        if self.media_url == old.media_url {
            self.ts_tail = old.ts_tail;
            self.demux.reset_transport();
        } else if self.demux.is_mpegts() {
            self.demux.reset_rendition();
            self.ts_tail = super::MpegTsVideoTail::new_rendition();
        }
    }

    fn merge_audio_progress(&mut self, old: &Self) {
        let Some(audio) = old.progress else { return };
        if let Some(progress) = &mut self.progress {
            if progress.discontinuity == audio.discontinuity {
                progress.msn = progress.msn.max(audio.msn);
                progress.samples.include_audio(audio.samples);
            }
        } else if self
            .active_discontinuity_sequence
            .is_none_or(|disc| disc == audio.discontinuity)
        {
            self.progress = Some(SampleProgress {
                samples: audio.samples.audio_only(),
                ..audio
            });
        }
    }

    /// A part number is local to a rendition. Skip only complete target
    /// prefixes, then use per-track DTS to trim the first overlapping part.
    fn remap_partial_cursor(&mut self, source: &Self, candidate: &MediaPlaylist) {
        let Some((msn, part)) = current_switch_cursor(source).filter(|(_, p)| *p > 0) else {
            return;
        };
        let current = source
            .last_media
            .as_ref()
            .filter(|(_, media)| same_discontinuity(media, candidate, msn));
        if current.is_none() {
            self.playback.partial = None;
        }
        let elapsed = current
            .and_then(|(_, media)| parts_at(media, msn))
            .and_then(|parts| prefix_duration(parts, part as usize))
            .unwrap_or_default();
        let Some(target) = parts_at(candidate, msn) else {
            return;
        };
        let mut total = Duration::ZERO;
        let count = target
            .iter()
            .take_while(|p| {
                let Some(next) = Duration::try_from_secs_f64(p.duration)
                    .ok()
                    .and_then(|d| total.checked_add(d))
                else {
                    return false;
                };
                if next > elapsed {
                    return false;
                }
                total = next;
                true
            })
            .count() as u32;
        if let Some(open) = &mut self.playback.partial
            && open.msn == msn
        {
            open.cursor = total;
        }
        self.last_consumed_part = count
            .checked_sub(1)
            .map(|p| (msn, p))
            .or_else(|| self.last_consumed_msn.map(|m| (m, u32::MAX)));
        self.next_expected_part = Some((msn, count));
    }
}

fn same_discontinuity(current: &MediaPlaylist, candidate: &MediaPlaylist, msn: u64) -> bool {
    let sequence_at = |media: &MediaPlaylist| {
        let mut sequence = media.discontinuity_sequence.unwrap_or_default();
        for segment in media.segments.iter().take_while(|s| s.sequence <= msn) {
            sequence = sequence.checked_add(u64::from(segment.discontinuity))?;
        }
        if compute_trailing_msn(media) == msn && media.trailing_discontinuity {
            sequence = sequence.checked_add(1)?;
        }
        Some(sequence)
    };
    sequence_at(current).is_some_and(|seq| Some(seq) == sequence_at(candidate))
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
    needs_independent: bool,
) -> Option<SwitchBoundary> {
    let msn = track.next_expected_msn?;
    let part = track
        .next_expected_part
        .filter(|&(part_msn, _)| part_msn == msn)
        .map_or(0, |(_, p)| p as usize);
    if part == 0 && !track.has_partial_progress_on(msn) {
        return can_switch_at_msn_start(mode, needs_independent, candidate, msn)
            .then_some(SwitchBoundary::AtCursor);
    }
    if part == 0 {
        return None;
    }

    let (_, current) = track.last_media.as_ref()?;
    if !same_discontinuity(current, candidate, msn) {
        return None;
    }
    let active_parts = parts_at(current, msn)?;
    let target_parts = parts_at(candidate, msn)?;
    let elapsed = prefix_duration(active_parts, part)?;
    if elapsed != prefix_duration(target_parts, part)? {
        return None;
    }
    if let Some(next) = target_parts.get(part) {
        // A newly selected audio rendition might only offer whole segments.
        // It cannot resume a partially delivered muxed audio segment by index.
        return (!change_audio && (!needs_independent || next.independent) && !next.gap)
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
    can_switch_at_msn_start(mode, needs_independent, candidate, msn.checked_add(1)?)
        .then_some(SwitchBoundary::AfterSegment(msn))
}

/// An empty live edge does not establish a playable boundary, even if its
/// next sequence number happens to match the active cursor.
fn can_switch_at_msn_start(
    mode: HlsPullMode,
    needs_independent: bool,
    candidate: &MediaPlaylist,
    msn: u64,
) -> bool {
    if mode == HlsPullMode::StandardSegments
        && !candidate.segments.iter().any(|s| s.sequence == msn)
    {
        return false;
    }
    if candidate
        .segments
        .iter()
        .find(|s| s.sequence == msn)
        .is_some_and(|s| s.gap && (mode == HlsPullMode::StandardSegments || s.parts.is_empty()))
    {
        return false;
    }
    parts_at(candidate, msn).is_some_and(|parts| {
        parts
            .first()
            .is_none_or(|part| !part.gap && (!needs_independent || part.independent))
    })
}

fn candidate_ended_before_cursor(track: &HlsTrackState, candidate: &MediaPlaylist) -> bool {
    if !candidate.end_list {
        return false;
    }
    let Some((msn, part)) = current_switch_cursor(track) else {
        return false;
    };
    if track.has_exhausted_endlist()
        && part == 0
        && candidate.trailing_parts.is_empty()
        && (!candidate.segments.is_empty() || candidate.skip.is_some())
        && compute_trailing_msn(candidate) == msn
    {
        return false;
    }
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
