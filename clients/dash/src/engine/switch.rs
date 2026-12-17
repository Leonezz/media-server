//! Prepare a layer change without touching the active decoder, retries or queued requests.
use dash_formats::{mpd::Mpd, types::MpdType};
use url::Url;

use super::{
    DashAction, DashPullEngine, DashTrackRole, MAX_MANIFEST_EXPANDED_SEGMENTS, MISSING_RETRY_DELAY,
    period::PeriodRefresh, plan::PreparedPeriod, selection::select_representations_for,
};
use crate::errors::{DashClientError, DashClientResult};

enum SwitchCandidate {
    SameRepresentation,
    Ready(Box<PreparedPeriod>),
    LaggingLive,
}

impl DashPullEngine {
    /// Request a Representation. A rejected request leaves playback unchanged.
    /// Returns whether the current Period needs new requests.
    pub fn set_preferred_layer(&mut self, layer: Option<String>) -> DashClientResult<bool> {
        let layer = layer.filter(|s| !s.is_empty());
        if self.pending_layer.as_ref() == Some(&layer) {
            return Ok(false);
        }
        if self.preferred_layer == layer {
            self.pending_layer = None;
            return Ok(false);
        }
        let Some((url, mpd, now_ms)) = &self.last_mpd else {
            self.preferred_layer = layer;
            return Ok(false);
        };
        let url = url.clone();
        let (_, candidate) = self.prepare_switch(&url, mpd, *now_ms, layer.as_deref())?;
        match candidate {
            SwitchCandidate::SameRepresentation => {
                // A different preference can still select the same current layer.
                self.pending_layer = None;
                self.preferred_layer = layer;
                return Ok(false);
            }
            SwitchCandidate::LaggingLive if self.static_seen => {
                self.pending_layer = None;
                return Ok(false);
            }
            SwitchCandidate::Ready(candidate) if self.static_seen => {
                self.preferred_layer = layer;
                if self.has_pending_retry() {
                    self.primary.schedule.committed_init_url = None;
                    self.ensure_retry_backoff_queued();
                } else {
                    self.commit_period(*candidate);
                }
            }
            SwitchCandidate::Ready(_) | SwitchCandidate::LaggingLive => {
                // Retain the playable cursor and requests until the fresh MPD
                // confirms the requested layer can still deliver the next segment.
                self.pending_layer = Some(layer);
                if self.has_pending_retry() {
                    self.ensure_retry_backoff_queued();
                } else {
                    self.enqueue_switch_manifest_reload(url);
                }
            }
        }
        Ok(true)
    }

    fn next_queued_primary_number(&self) -> Option<u64> {
        self.queue.iter().find_map(|action| match action {
            DashAction::FetchSegment {
                role: DashTrackRole::Primary,
                number,
                ..
            } => Some(*number),
            _ => None,
        })
    }

    fn active_layer_has_playable_primary(
        &self,
        url: &Url,
        mpd: &Mpd,
        now_ms: i64,
        refresh: PeriodRefresh,
    ) -> bool {
        if self.next_queued_primary_number().is_some() {
            return true;
        }
        let active_pref = self
            .primary
            .schedule
            .representation
            .as_deref()
            .or(self.preferred_layer.as_deref());
        self.prepare_period(
            url,
            mpd,
            now_ms,
            active_pref,
            refresh,
            MAX_MANIFEST_EXPANDED_SEGMENTS,
        )
        .is_ok_and(|active_prep| !active_prep.primary_plan.segments.is_empty())
    }

    fn prepare_switch(
        &self,
        url: &Url,
        mpd: &Mpd,
        now_ms: i64,
        layer: Option<&str>,
    ) -> DashClientResult<(PeriodRefresh, SwitchCandidate)> {
        let refresh = self.validate_mpd_for_layer(mpd, now_ms, layer)?;
        let mut candidate = SwitchCandidate::SameRepresentation;
        if let Some(index) = refresh.active_index() {
            let (selected, _) = select_representations_for(&mpd.periods[index], layer)?;
            if self.primary.schedule.representation.as_deref() != Some(&selected.rep.id) {
                let prepared = self.prepare_period(
                    url,
                    mpd,
                    now_ms,
                    layer,
                    refresh,
                    MAX_MANIFEST_EXPANDED_SEGMENTS,
                )?;
                if self.require_complete {
                    if let Some(number) = self.next_queued_primary_number() {
                        let target = self
                            .primary
                            .schedule
                            .segment_intervals
                            .get(&number)
                            .map(|iv| iv.start())
                            .or(self.primary.schedule.consumed_media_end);
                        let covered = match target {
                            Some(t) => prepared.covers_primary_boundary(t),
                            None => !prepared.primary_plan.segments.is_empty(),
                        };
                        if !covered {
                            return Err(DashClientError::MissingSegment { number });
                        }
                    }
                    candidate = SwitchCandidate::Ready(Box::new(prepared));
                } else if prepared.primary_plan.segments.is_empty()
                    && self.active_layer_has_playable_primary(url, mpd, now_ms, refresh)
                {
                    candidate = SwitchCandidate::LaggingLive;
                } else {
                    candidate = SwitchCandidate::Ready(Box::new(prepared));
                }
            }
        }
        self.validate_layer_urls(url, mpd, layer)?;
        Ok((refresh, candidate))
    }

    /// A fresh MPD may invalidate a previously valid choice. In that case the
    /// caller schedules the retained layer, propagating any actual media error.
    pub(super) fn try_pending_layer(
        &mut self,
        url: &Url,
        mpd: &Mpd,
        now_ms: i64,
    ) -> DashClientResult<bool> {
        let Some(layer) = self.pending_layer.take() else {
            return Ok(false);
        };
        let Ok((refresh, candidate)) = self.prepare_switch(url, mpd, now_ms, layer.as_deref())
        else {
            return Ok(false);
        };
        match candidate {
            SwitchCandidate::LaggingLive => {
                if mpd.mpd_type == MpdType::Dynamic {
                    self.pending_layer = Some(layer);
                }
                Ok(false)
            }
            SwitchCandidate::Ready(candidate) => {
                self.apply_period_refresh(mpd, refresh)?;
                if self.manifest_url.is_none() {
                    self.manifest_url = Some(url.clone());
                }
                self.preferred_layer = layer;
                self.static_seen = mpd.mpd_type != MpdType::Dynamic;
                self.commit_period(*candidate);
                Ok(true)
            }
            SwitchCandidate::SameRepresentation => {
                self.apply_period_refresh(mpd, refresh)?;
                if self.manifest_url.is_none() {
                    self.manifest_url = Some(url.clone());
                }
                self.preferred_layer = layer;
                self.schedule_mpd(url, mpd, now_ms)?;
                Ok(true)
            }
        }
    }

    /// Insert a manifest reload after any leading `Audio` actions that belong to an
    /// already-started/consumed `Primary` step, before the next `Primary` segment.
    fn enqueue_switch_manifest_reload(&mut self, url: Url) {
        let mut insert_idx = 0usize;
        let mut iter = self.queue.iter().peekable();
        if matches!(
            iter.peek(),
            Some(DashAction::FetchInit {
                role: DashTrackRole::Audio,
                ..
            })
        ) && matches!(
            self.queue.get(1),
            Some(DashAction::FetchSegment {
                role: DashTrackRole::Audio,
                ..
            })
        ) {
            insert_idx = 1;
            iter.next();
        }
        while let Some(DashAction::FetchSegment {
            role: DashTrackRole::Audio,
            ..
        }) = iter.peek()
        {
            insert_idx += 1;
            iter.next();
        }
        if !self
            .queue
            .iter()
            .take(insert_idx + 1)
            .any(|a| matches!(a, DashAction::FetchManifest(_)))
        {
            self.queue
                .insert(insert_idx, DashAction::FetchManifest(url));
        }
    }

    fn ensure_retry_backoff_queued(&mut self) {
        if matches!(self.queue.front(), Some(DashAction::WaitThenReload { .. })) {
            return;
        }
        self.queue.clear();
        if let Some(ref url) = self.manifest_url {
            self.queue.push_back(DashAction::WaitThenReload {
                delay: MISSING_RETRY_DELAY,
                url: url.clone(),
            });
        }
    }
}
