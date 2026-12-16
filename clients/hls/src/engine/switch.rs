//! Keep a playable rendition until the requested layer has a safe boundary.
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
        let is_checking = self
            .pending_variant
            .as_ref()
            .is_some_and(|pending| pending.checking);
        if !is_checking {
            return true;
        }

        let mut rolled_over_msn: Option<u64> = None;
        let can_switch = if self.primary.has_exhausted_endlist() {
            true
        } else if let Some((msn, part)) = self.primary.next_expected_part {
            if let Some(seg) = media.segments.iter().find(|seg| seg.sequence == msn) {
                if seg.parts.is_empty() {
                    part == 0 && !self.primary.has_partial_progress_on(msn)
                } else {
                    let cnt = seg.parts.len() as u32;
                    if part < cnt {
                        seg.parts[part as usize].independent && !seg.parts[part as usize].gap
                    } else if part == cnt {
                        rolled_over_msn = Some(msn);
                        is_msn_start_independent(media, msn.saturating_add(1))
                    } else {
                        false
                    }
                }
            } else if super::playlist::compute_trailing_msn(media) == msn {
                media
                    .trailing_parts
                    .get(part as usize)
                    .is_some_and(|p| p.independent && !p.gap)
            } else {
                false
            }
        } else if let Some(next_msn) = self.primary.next_expected_msn {
            is_msn_start_independent(media, next_msn)
        } else {
            true
        };

        if !can_switch && let Some(current) = self.primary.media_url.clone() {
            if let Some(pending) = &mut self.pending_variant {
                pending.checking = false;
            }
            self.request_primary(current);
            return false;
        }

        if let Some(done_msn) = rolled_over_msn {
            self.primary.mark_segment_consumed(done_msn);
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
                    let primary_known_counts = self.primary.known_segment_part_counts.clone();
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
                            track.known_segment_part_counts = primary_known_counts;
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

fn is_msn_start_independent(media: &MediaPlaylist, msn: u64) -> bool {
    if let Some(seg) = media.segments.iter().find(|seg| seg.sequence == msn) {
        if seg.parts.is_empty() {
            true
        } else {
            seg.parts[0].independent && !seg.parts[0].gap
        }
    } else if super::playlist::compute_trailing_msn(media) == msn {
        media
            .trailing_parts
            .first()
            .is_some_and(|p| p.independent && !p.gap)
    } else {
        false
    }
}
