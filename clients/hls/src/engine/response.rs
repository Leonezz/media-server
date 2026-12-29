//! Commit completed requests, recover missing media and verify ordered EOF.
//! Response-local sample positions become visible only after delivery succeeds.
use httpfmp4_client::engine::MpegTsBoundary;
use httpfmp4_client::segmented::{MediaProgress, SegmentContinuation, TrackInput, TrackResponse};

use super::{
    HlsAction, HlsInit, HlsPullEngine, HlsTrackRole, MISSING_RETRY_DELAY, MediaRequest,
    SampleProgress, strip_hls_query,
};
use crate::errors::{HlsClientError, HlsClientResult};

impl HlsPullEngine {
    /// A trailing playlist can grow until it ends. A listed full segment
    /// already closes its last part, even when other segments follow.
    pub(crate) fn part_ends_segment(&self, role: HlsTrackRole, msn: u64, part: u32) -> bool {
        let track = match role {
            HlsTrackRole::Primary => &self.primary,
            HlsTrackRole::Audio => self.audio.as_ref().expect("scheduled audio track"),
        };
        let Some((_, media)) = &track.last_media else {
            return false;
        };
        (media.end_list || super::playlist::compute_trailing_msn(media) != msn)
            && super::playlist::parts_at(media, msn)
                .is_some_and(|parts| parts.len() == part.saturating_add(1) as usize)
    }

    fn sync_ts_timelines(&mut self) {
        if let Some(audio) = &mut self.audio
            && self.primary.active_discontinuity_sequence.unwrap_or(0)
                == audio.active_discontinuity_sequence.unwrap_or(0)
        {
            if self.primary.demux.is_mpegts() && audio.demux.is_mpegts() {
                self.primary.demux.pair_timelines(&mut audio.demux);
            } else if let Some(origin) = self.primary.demux.ts_origin_ticks() {
                audio.demux.set_peer_ts_origin(Some(origin));
            } else if let Some(origin) = audio.demux.ts_origin_ticks() {
                self.primary.demux.set_peer_ts_origin(Some(origin));
            }
        }
    }

    pub fn note_init_fetched(&mut self, role: HlsTrackRole, init: HlsInit) {
        if let Some(track) = self.track_mut(role) {
            track.note_discontinuity_sequence(init.discontinuity_sequence);
            if !track.may_have_video() {
                track.awaiting_independent_part = false;
                track.awaiting_video_keyframe = false;
            }
            let map_msn = track.dispatched_init_msn.take().or(track.next_expected_msn);
            track.committed_init = Some(init);
            track.committed_init_msn = map_msn;
        }
        if let Some(audio) = &mut self.audio
            && let Some(epoch) = self.primary.timeline_epoch()
            && audio.timeline_epoch() == Some(epoch)
        {
            self.primary.demux.pair_timelines(&mut audio.demux);
        }
    }

    pub fn note_segment_fetched(&mut self, role: HlsTrackRole, msn: u64) {
        self.segments_fetched += 1;
        if let Some(track) = self.track_mut(role) {
            track.commit_response_progress();
            if !track.may_have_video() {
                track.awaiting_independent_part = false;
                track.awaiting_video_keyframe = false;
            }
            track.missing_segment_attempts.remove(&msn);
            track.missing_part_attempts.retain(|&(m, _), _| m != msn);
            track.mark_segment_consumed(msn);
            track.awaiting_independent_part = false;
        }
        self.sync_ts_timelines();
        self.promote_audio_reload_if_starved();
    }

    pub fn note_part_fetched(&mut self, role: HlsTrackRole, msn: u64, part: u32) {
        self.parts_fetched += 1;
        let mut segment_completed = false;
        if let Some(track) = self.track_mut(role) {
            track.commit_response_progress();
            if !track.may_have_video() {
                track.awaiting_independent_part = false;
                track.awaiting_video_keyframe = false;
            }
            let prev_msn = track.last_consumed_msn;
            track.missing_part_attempts.remove(&(msn, part));
            track.mark_part_consumed(msn, part);
            track.awaiting_independent_part = false;
            segment_completed = track.last_consumed_msn != prev_msn;
        }
        self.sync_ts_timelines();
        if role == HlsTrackRole::Audio || segment_completed {
            self.promote_audio_reload_if_starved();
        }
    }

    /// Record a missing full segment (`404` or empty body) for `role` and enqueue its per-track
    /// retry/recovery inside [`HlsPullEngine`] so concurrent switches on another track preserve it.
    pub fn schedule_missing_segment(
        &mut self,
        role: HlsTrackRole,
        msn: u64,
    ) -> HlsClientResult<()> {
        self.schedule_missing_media(role, msn, None)
    }

    pub fn schedule_missing_part(
        &mut self,
        role: HlsTrackRole,
        msn: u64,
        part: u32,
    ) -> HlsClientResult<()> {
        self.schedule_missing_media(role, msn, Some(part))
    }

    fn schedule_missing_media(
        &mut self,
        role: HlsTrackRole,
        msn: u64,
        part: Option<u32>,
    ) -> HlsClientResult<()> {
        let Some(track) = self.track_mut(role) else {
            return Ok(());
        };
        let attempts = match part {
            Some(part) => track.missing_part_attempts.entry((msn, part)).or_default(),
            None => track.missing_segment_attempts.entry(msn).or_default(),
        };
        *attempts = attempts.saturating_add(1);
        if *attempts >= 2 {
            return self.finish_media_gap(role, msn, part);
        }
        track.response_progress = None;
        track.pending_reload = None;
        let media_base = track.media_url.clone();
        self.queue.retain(|a| a.role() != Some(role));
        if let Some(base) = media_base {
            self.enqueue_front(HlsAction::WaitThenReload {
                role,
                delay: MISSING_RETRY_DELAY,
                url: strip_hls_query(&base),
            });
        }
        Ok(())
    }

    /// A missing response exhausted its retry, or the decoder already
    /// consumed its transport packets. Both leave the same delivery gap.
    pub(crate) fn finish_media_gap(
        &mut self,
        role: HlsTrackRole,
        msn: u64,
        part: Option<u32>,
    ) -> HlsClientResult<()> {
        let require_complete = self.require_complete;
        let (end_list_seen, backoff_delay, media_base, saved_media) = {
            let Some(track) = self.track_mut(role) else {
                return Ok(());
            };
            track.response_progress = None;
            track.pending_reload = None;
            if !require_complete {
                if let Some(part) = part {
                    track.missing_part_attempts.remove(&(msn, part));
                    track.mark_part_consumed(msn, part);
                } else {
                    track.missing_segment_attempts.remove(&msn);
                    track.mark_segment_consumed(msn);
                }
                track.skip_media();
            }
            (
                track.end_list_seen,
                track.unchanged_backoff_delay(),
                track.media_url.clone(),
                track.last_media.clone(),
            )
        };

        if require_complete {
            self.queue.retain(|a| a.role() != Some(role));
            return Err(match part {
                Some(part) => HlsClientError::MissingPart { msn, part },
                None => HlsClientError::MissingSegment { msn },
            });
        }

        if part.is_some() {
            self.parts_skipped += 1;
        } else {
            self.segments_skipped += 1;
        }
        if let Some((saved_url, saved_playlist)) = saved_media {
            self.schedule_media_playlist(role, &saved_url, &saved_playlist, None)?;
            if self.queue.iter().any(|a| a.role() == Some(role)) || end_list_seen {
                return Ok(());
            }
        } else {
            self.queue.retain(|a| a.role() != Some(role));
            if end_list_seen {
                return Ok(());
            }
        }

        if let Some(track) = self.track_mut(role) {
            track.pending_reload = None;
        }
        if let Some(base) = media_base {
            self.enqueue_front(HlsAction::WaitThenReload {
                role,
                delay: backoff_delay,
                url: strip_hls_query(&base),
            });
        }
        Ok(())
    }

    pub(crate) fn track_input(
        &mut self,
        role: HlsTrackRole,
        request: MediaRequest,
    ) -> TrackInput<'_> {
        self.sync_ts_timelines();
        let track = match role {
            HlsTrackRole::Primary => &mut self.primary,
            HlsTrackRole::Audio => self
                .audio
                .as_mut()
                .expect("only selected audio tracks have scheduled requests"),
        };
        let disc_seq = track.active_discontinuity_sequence.unwrap_or(0);
        let continuation = match request {
            MediaRequest::Init => {
                SegmentContinuation::default().with_mpegts_tail(&mut track.ts_tail)
            }
            MediaRequest::Media(msn) => {
                let fallback_iv = track
                    .segment_keys
                    .get(&msn)
                    .and_then(|k| k.effective_iv(msn));
                track.demux.set_fallback_constant_iv(fallback_iv);
                // A different part grid, a promoted full segment or a previously
                // advanced audio track can all overlap the same media time.
                // A request can still return 404. Commit its samples only on
                // successful completion, retaining the previous handoff floor.
                let progress = track.response_progress.insert(
                    track
                        .progress
                        .filter(|p| p.discontinuity == disc_seq)
                        .map(|p| SampleProgress {
                            msn: p.msn.max(msn),
                            ..p
                        })
                        .unwrap_or(SampleProgress {
                            msn,
                            discontinuity: disc_seq,
                            samples: MediaProgress::default(),
                        }),
                );
                SegmentContinuation::resume(&mut progress.samples)
                    .with_mpegts_tail(&mut track.ts_tail)
                    .with_discontinuity_sequence(disc_seq)
            }
        };
        TrackInput {
            track: TrackResponse {
                primary: role == HlsTrackRole::Primary,
                require_complete: self.require_complete,
                continuation,
                demux: &mut track.demux,
                awaiting_video_keyframe: &mut track.awaiting_video_keyframe,
            },
            sequencer: &mut self.sequencer,
            chunk_counter: None,
        }
    }

    /// Only an ended rendition can certify the final access unit. Shutdown,
    /// missing media, a variant switch or a discontinuity cannot do so.
    pub(crate) fn end_input(
        &mut self,
        role: HlsTrackRole,
        boundary: MpegTsBoundary,
    ) -> Option<TrackInput<'_>> {
        let track = match role {
            HlsTrackRole::Primary => &mut self.primary,
            HlsTrackRole::Audio => self.audio.as_mut()?,
        };
        if (boundary == MpegTsBoundary::Stream && !track.is_finished()) || !track.demux.is_mpegts()
        {
            return None;
        }
        let sequence = track.active_discontinuity_sequence.unwrap_or(0);
        let continuation = track
            .progress
            .as_mut()
            .filter(|p| p.discontinuity == sequence)
            .map(|p| SegmentContinuation::resume(&mut p.samples))
            .unwrap_or_default()
            .with_mpegts_tail(&mut track.ts_tail)
            .with_discontinuity_sequence(sequence);
        Some(TrackInput {
            track: TrackResponse {
                primary: role == HlsTrackRole::Primary,
                require_complete: self.require_complete,
                continuation,
                demux: &mut track.demux,
                awaiting_video_keyframe: &mut track.awaiting_video_keyframe,
            },
            sequencer: &mut self.sequencer,
            chunk_counter: None,
        })
    }

    /// Commit the clock reset only after the old source map was consumed.
    pub fn note_timeline_finished(&mut self, role: HlsTrackRole, next_sequence: u64) {
        if let Some(track) = self.track_mut(role) {
            track.note_discontinuity_sequence(next_sequence);
        }
    }

    pub fn finish_eof(&self) -> HlsClientResult<()> {
        if self.require_complete {
            for track in [Some(&self.primary), self.audio.as_ref()]
                .into_iter()
                .flatten()
            {
                if let Some(&msn) = track.missing_segment_attempts.keys().min() {
                    return Err(HlsClientError::MissingSegment { msn });
                }
                if let Some(&(msn, part)) = track.missing_part_attempts.keys().min() {
                    return Err(HlsClientError::MissingPart { msn, part });
                }
            }
        }
        self.primary.demux.finish_eof()?;
        if let Some(ref audio) = self.audio {
            audio.demux.finish_eof()?;
        }
        Ok(())
    }
}
