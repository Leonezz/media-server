//! Keep a playable rendition until the requested layer has a safe boundary.
use std::time::Duration;

use hls_formats::types::PartialSegment;

use super::{HlsAction, HlsPullEngine, HlsTrackRole, HlsTrackState, MediaPlaylist, Step, Url};

pub(super) struct PendingVariant {
    primary: Url,
    audio: Option<Url>,
    pub(super) checking: bool,
    pub(super) checked_at: Option<(u64, Option<u32>)>,
}

impl HlsPullEngine {
    fn should_stage_variant_switch(&self) -> bool {
        self.require_complete
            && self.mode == super::HlsPullMode::AutoLowLatency
            && self.primary.may_have_video()
            && self.primary.has_consumed_or_partial_media()
            && !self.primary.has_exhausted_endlist()
            && self.primary.uses_ll_parts()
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
        let switched = self.primary.media_url.as_ref() != Some(&primary);
        if switched || cancelled {
            self.request_primary(primary.clone());
        }
        if switched {
            if self.should_stage_variant_switch() {
                self.pending_variant = Some(PendingVariant {
                    primary,
                    audio,
                    checking: true,
                    checked_at: None,
                });
                return true;
            }
            self.primary.switch_variant(primary);
        }
        self.switch_audio(audio) || switched || cancelled
    }

    fn request_primary(&mut self, url: Url) {
        self.queue
            .retain(|a| a.role() != Some(HlsTrackRole::Primary));
        self.enqueue_front(HlsAction::FetchPlaylist {
            role: HlsTrackRole::Primary,
            url,
        });
    }

    /// Called only after a response from the active primary has committed.
    pub(super) fn recheck_variant(&mut self, role: HlsTrackRole) {
        if role != HlsTrackRole::Primary {
            return;
        }
        if self.primary.has_exhausted_endlist() {
            self.pending_variant = None;
            return;
        }
        if let Some(pending) = &mut self.pending_variant
            && !pending.checking
        {
            pending.checking = true;
            let url = pending.primary.clone();
            self.request_primary(url);
        }
    }

    pub(super) fn accept_variant(&mut self, media: &MediaPlaylist) -> bool {
        let Some(pending) = self.pending_variant.as_mut().filter(|p| p.checking) else {
            return true;
        };
        let current_audio = self.audio.as_ref().and_then(|t| t.media_url.as_ref());
        let change_audio = current_audio != pending.audio.as_ref();
        let Some(boundary) = switch_boundary(&self.primary, media, change_audio) else {
            pending.checking = false;
            if let Some(current) = self.primary.media_url.clone() {
                self.request_primary(current);
            }
            return false;
        };

        if let SwitchBoundary::AfterSegment(msn) = boundary {
            self.primary.mark_segment_consumed(msn);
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
                self.audio = None;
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
    track: &HlsTrackState,
    candidate: &MediaPlaylist,
    change_audio: bool,
) -> Option<SwitchBoundary> {
    let msn = track.next_expected_msn?;
    let part = track
        .next_expected_part
        .filter(|&(part_msn, _)| part_msn == msn)
        .map_or(0, |(_, p)| p as usize);
    if part == 0 {
        return is_msn_start_independent(candidate, msn).then_some(SwitchBoundary::AtCursor);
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
    is_msn_start_independent(candidate, msn.checked_add(1)?)
        .then_some(SwitchBoundary::AfterSegment(msn))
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
    (!media.trailing_parts.is_empty() && super::playlist::compute_trailing_msn(media) == msn)
        .then_some(&media.trailing_parts)
}

fn is_msn_start_independent(media: &MediaPlaylist, msn: u64) -> bool {
    parts_at(media, msn).is_some_and(|parts| {
        parts
            .first()
            .is_none_or(|part| part.independent && !part.gap)
    })
}
