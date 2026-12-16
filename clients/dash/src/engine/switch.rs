//! Prepare a layer change without touching the active decoder, retries or queued requests.
use dash_formats::{mpd::Mpd, types::MpdType};
use url::Url;

use super::{
    DashAction, DashPullEngine, DashTrackRole, MAX_MANIFEST_EXPANDED_SEGMENTS, MISSING_RETRY_DELAY,
    period::PeriodRefresh, plan::PreparedPeriod, selection::select_representations_for,
};
use crate::errors::{DashClientError, DashClientResult};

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
        let (_, candidate) = self.prepare_switch(url, mpd, *now_ms, layer.as_deref())?;
        let Some(candidate) = candidate else {
            // A different preference can still select the same current layer.
            self.pending_layer = None;
            self.preferred_layer = layer;
            return Ok(false);
        };

        if self.static_seen {
            self.preferred_layer = layer;
            if self.has_pending_retry() {
                self.primary.schedule.committed_init_url = None;
                self.ensure_retry_backoff_queued();
            } else {
                self.commit_period(candidate);
            }
        } else {
            // Retain the playable cursor and requests until the fresh MPD
            // confirms the requested layer can still deliver the next segment.
            self.pending_layer = Some(layer);
            if self.has_pending_retry() {
                self.ensure_retry_backoff_queued();
            } else if !matches!(self.queue.front(), Some(DashAction::FetchManifest(_))) {
                self.queue
                    .push_front(DashAction::FetchManifest(url.clone()));
            }
        }
        Ok(true)
    }

    fn prepare_switch(
        &self,
        url: &Url,
        mpd: &Mpd,
        now_ms: i64,
        layer: Option<&str>,
    ) -> DashClientResult<(PeriodRefresh, Option<PreparedPeriod>)> {
        let refresh = self.validate_mpd_for_layer(mpd, now_ms, layer)?;
        let mut candidate = None;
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
                if self.require_complete
                    && let Some(number) = self.queue.iter().find_map(|action| match action {
                        DashAction::FetchSegment {
                            role: DashTrackRole::Primary,
                            number,
                            ..
                        } => Some(*number),
                        _ => None,
                    })
                    && !prepared.starts_with(number)
                {
                    return Err(DashClientError::MissingSegment { number });
                }
                candidate = Some(prepared);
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
        self.apply_period_refresh(mpd, refresh)?;
        self.preferred_layer = layer;
        if let Some(candidate) = candidate {
            self.static_seen = mpd.mpd_type == MpdType::Static;
            self.commit_period(candidate);
        } else {
            self.schedule_mpd(url, mpd, now_ms)?;
        }
        Ok(true)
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
