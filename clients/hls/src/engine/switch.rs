//! Keep a playable rendition until the requested layer has a safe boundary.
use super::{HlsAction, HlsPullEngine, HlsTrackRole, HlsTrackState, MediaPlaylist, Step, Url};

pub(super) struct PendingVariant {
    primary: Url,
    audio: Option<Url>,
    checking: bool,
}

impl HlsPullEngine {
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
            if self.require_complete
                && self.mode == super::HlsPullMode::AutoLowLatency
                && self.primary.may_have_video()
                && self.primary.next_expected_part.is_some()
            {
                self.pending_variant = Some(PendingVariant {
                    primary,
                    audio,
                    checking: true,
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
        if role == HlsTrackRole::Primary
            && let Some(pending) = &mut self.pending_variant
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
        if let Some((msn, part)) = self.primary.next_expected_part {
            let parts = media
                .segments
                .iter()
                .find(|seg| seg.sequence == msn)
                .map(|s| &s.parts)
                .or_else(|| {
                    (super::playlist::compute_trailing_msn(media) == msn)
                        .then_some(&media.trailing_parts)
                });
            let independent = parts
                .and_then(|parts| parts.get(part as usize))
                .is_some_and(|p| p.independent && !p.gap);
            if !independent && let Some(current) = self.primary.media_url.clone() {
                pending.checking = false;
                self.request_primary(current);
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
                    let audio_track = self.audio.get_or_insert_with(|| {
                        HlsTrackState::new(HlsTrackRole::Audio, self.demux_config.clone())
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
                            }) | Step::Part {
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
