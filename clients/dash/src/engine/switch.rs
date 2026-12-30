//! Prepare a layer change without touching the active decoder, retries or queued requests.
use client_utils::tap::TapSequencer;
use dash_formats::{mpd::Mpd, types::MpdType};
use httpfmp4_client::{
    engine::HttpFmp4DemuxEngine,
    errors::HttpFmp4ClientError,
    segmented::{AccessPointProbe, SegmentContinuation, SegmentKind, TrackInput, TrackResponse},
};
use url::Url;

use super::{
    DashAction, DashPullEngine, DashTrackRole, MAX_MANIFEST_EXPANDED_SEGMENTS, MISSING_RETRY_DELAY,
    period::PeriodRefresh, plan::PreparedPeriod, selection::select_representations_for,
};
use crate::errors::{DashClientError, DashClientResult};

enum LayerRequest {
    Direct,
    Control,
}

enum SwitchCandidate {
    SameRepresentation,
    Ready(Box<PreparedPeriod>),
    NoContinuation,
}

pub(super) enum LayerUpdate {
    Applied,
    Retain(Option<DashClientError>),
}

pub(super) enum PendingLayer {
    AwaitManifest(Option<String>),
    Probing(Box<LayerProbe>),
    AfterPrimary(Option<String>),
}

impl PendingLayer {
    fn target(&self) -> &Option<String> {
        match self {
            Self::AwaitManifest(layer) | Self::AfterPrimary(layer) => layer,
            Self::Probing(probe) => &probe.layer,
        }
    }

    pub(super) fn probe(&mut self) -> Option<&mut LayerProbe> {
        match self {
            Self::Probing(probe) => Some(probe),
            _ => None,
        }
    }
}

/// The active demuxer and audio queue remain untouched until the candidate's
/// first unseen video sample is independently decodable.
pub(super) struct LayerProbe {
    layer: Option<String>,
    candidate: PreparedPeriod,
    fallback: ProbeFallback,
    demux: HttpFmp4DemuxEngine,
    access: AccessPointProbe,
    pub(super) chunks_received: u64,
}

enum ProbeFallback {
    RetainQueue,
    ReplanFromReload,
}

impl LayerProbe {
    pub(super) fn next_action(&mut self) -> DashAction {
        let plan = &mut self.candidate.primary_plan;
        if let Some(url) = plan.init_url.take() {
            return DashAction::FetchInit {
                role: DashTrackRole::Primary,
                url,
            };
        }
        plan.segments
            .first()
            .expect("a switch probe has a media candidate")
            .clone()
    }

    pub(super) fn note_init_fetched(
        &mut self,
        url: &Url,
        active_primary: &HttpFmp4DemuxEngine,
        active_audio: Option<&HttpFmp4DemuxEngine>,
    ) {
        self.candidate.primary.committed_init_url = Some(url.clone());
        if active_primary.has_committed_timeline() {
            self.demux.align_timeline_with(active_primary);
        } else if let Some(audio) = active_audio {
            self.demux.align_timeline_with(audio);
        }
    }

    pub(super) fn is_accepted(&self) -> bool {
        self.access.is_accepted()
    }

    pub(super) fn demux(&self) -> &HttpFmp4DemuxEngine {
        &self.demux
    }

    pub(super) fn input<'a>(
        &'a mut self,
        require_complete: bool,
        sequencer: &'a mut TapSequencer,
        chunked: bool,
    ) -> TrackInput<'a> {
        let track = &mut self.candidate.primary;
        TrackInput {
            track: TrackResponse {
                primary: true,
                require_complete,
                continuation: SegmentContinuation::resume_at(
                    &mut track.progress,
                    track.timestamp_shift_ns,
                )
                .with_access_point_probe(&mut self.access),
                demux: &mut self.demux,
                awaiting_video_keyframe: &mut track.awaiting_video_keyframe,
            },
            sequencer,
            chunk_counter: chunked.then_some(&mut self.chunks_received),
        }
    }
}

impl DashPullEngine {
    /// Request a Representation. A rejected request leaves playback unchanged.
    /// Returns whether the current Period needs new requests.
    pub fn set_preferred_layer(&mut self, layer: Option<String>) -> DashClientResult<bool> {
        self.select_layer(layer, LayerRequest::Direct)
    }

    /// SelectLayer and implicit retries have no reply channel. Only rejecting
    /// the candidate is recoverable. Failure to restore the active queue
    /// while superseding a probe still terminates the session.
    pub(crate) fn apply_layer_control(&mut self, layer: Option<String>) -> DashClientResult<()> {
        self.select_layer(layer, LayerRequest::Control).map(drop)
    }

    fn select_layer(
        &mut self,
        layer: Option<String>,
        request: LayerRequest,
    ) -> DashClientResult<bool> {
        let layer = layer.filter(|s| !s.is_empty());
        if self.pending_layer.as_ref().is_some_and(|pending| {
            !matches!(pending, PendingLayer::AfterPrimary(_)) && pending.target() == &layer
        }) {
            return Ok(false);
        }
        // A newer command supersedes any speculative config and decoder,
        // while preserving any already-accepted partial probe progress.
        self.supersede_pending_layer()?;
        if self.preferred_layer == layer {
            return Ok(false);
        }
        let Some((url, mpd, now_ms)) = &self.last_mpd else {
            self.preferred_layer = layer;
            return Ok(false);
        };
        let url = url.clone();
        let (_, candidate) = match self.prepare_switch_at(
            &url,
            mpd,
            *now_ms,
            layer.as_deref(),
            self.current_period(),
        ) {
            Err(error) if matches!(request, LayerRequest::Control) => {
                self.layer_failures.record("dash.select", &error);
                return Ok(false);
            }
            result => result?,
        };
        match candidate {
            SwitchCandidate::SameRepresentation => {
                // A different preference can still select the same current layer.
                self.preferred_layer = layer;
                return Ok(false);
            }
            SwitchCandidate::NoContinuation
                if self.can_advance(mpd.periods.len()) && !self.has_queued_media() =>
            {
                self.preferred_layer = layer;
                return Ok(false);
            }
            SwitchCandidate::NoContinuation if self.static_seen => {
                if self.active_period_idx + 1 < mpd.periods.len() {
                    self.pending_layer = Some(PendingLayer::AfterPrimary(layer));
                }
                return Ok(false);
            }
            SwitchCandidate::Ready(candidate) if self.static_seen && !self.has_pending_retry() => {
                self.commit_or_probe(layer, *candidate, ProbeFallback::RetainQueue);
            }
            SwitchCandidate::Ready(_) | SwitchCandidate::NoContinuation => {
                // Retain the playable cursor and requests until the fresh MPD
                // confirms the requested layer can still deliver the next segment.
                self.pending_layer = Some(PendingLayer::AwaitManifest(layer));
                if self.has_pending_retry() {
                    self.ensure_retry_backoff_queued();
                } else {
                    self.enqueue_switch_manifest_reload(url);
                }
            }
        }
        Ok(true)
    }

    fn commit_or_probe(
        &mut self,
        layer: Option<String>,
        candidate: PreparedPeriod,
        fallback: ProbeFallback,
    ) {
        // Segment alignment says nothing about independent decoding. Even
        // an exactly aligned first sample may depend on the preceding GOP.
        let continuing_video = candidate.primary.awaiting_video_keyframe
            && self.primary.schedule.has_delivered_period_media()
            && self
                .primary
                .demux
                .file_info()
                .is_some_and(|info| info.video_codec.is_some());
        if continuing_video {
            let mut demux = self.purpose.dash_demux(self.demux_config.clone());
            demux.select_dash_mpeg_audio(candidate.primary.mpeg_audio);
            demux.set_manifest_codecs(candidate.primary.codecs);
            self.pending_layer = Some(PendingLayer::Probing(Box::new(LayerProbe {
                layer,
                candidate,
                fallback,
                demux,
                access: AccessPointProbe::default(),
                chunks_received: 0,
            })));
        } else {
            self.preferred_layer = layer;
            self.commit_period(candidate);
        }
    }

    /// A missing or dependent probe is not a gap in the active track. Retry
    /// only after playing through this boundary on the retained decoder.
    pub(super) fn reject_uncommitted_probe(&mut self) -> DashClientResult<bool> {
        let Some(PendingLayer::Probing(probe)) = self.pending_layer.as_ref() else {
            return Ok(false);
        };
        if probe.access.is_accepted() {
            return Ok(false);
        }
        let replan = matches!(probe.fallback, ProbeFallback::ReplanFromReload);
        self.pending_layer = Some(PendingLayer::AfterPrimary(probe.layer.clone()));
        if replan && let Some((url, mpd, now)) = self.last_mpd.clone() {
            // The reload may have published the final static tail while
            // the original queue was held. Resume against the same window.
            self.validate_mpd_for_layer(&mpd, now, self.preferred_layer.as_deref())?;
            self.validate_layer_urls(&url, &mpd, self.preferred_layer.as_deref())?;
            self.schedule_mpd(&url, &mpd, now)?;
        }
        Ok(true)
    }

    pub(crate) fn reject_probe_response(
        &mut self,
        kind: SegmentKind,
        failure: Option<HttpFmp4ClientError>,
    ) -> DashClientResult<()> {
        self.reject_uncommitted_probe()?;
        if let Some(error) = failure {
            let stage = match kind {
                SegmentKind::Initialization => "probe.init",
                SegmentKind::Media | SegmentKind::Part => "probe.media",
                SegmentKind::Subtitle => "probe.subtitle",
            };
            self.layer_failures.record(stage, &error);
        }
        Ok(())
    }

    fn adopt_accepted_probe(&mut self, completed_segment: Option<u64>) -> bool {
        let Some(PendingLayer::Probing(mut probe)) = self.pending_layer.take_if(
            |pending| matches!(pending, PendingLayer::Probing(probe) if probe.access.is_accepted()),
        ) else {
            return false;
        };
        probe.candidate.primary.period_delivered = true;
        self.preferred_layer = probe.layer;
        self.chunks_received = self.chunks_received.saturating_add(probe.chunks_received);
        self.primary.demux.adopt(probe.demux);
        self.primary.response_progress = None;
        self.commit_period(probe.candidate);
        if let Some(audio) = &mut self.audio
            && self.primary.schedule.committed_init_url.is_some()
            && audio.schedule.committed_init_url.is_some()
        {
            self.primary.demux.pair_timelines(&mut audio.demux);
        }
        if let Some(number) = completed_segment {
            // The first media request already ran. Preserve its paired audio
            // and the relative order of all remaining operations.
            self.queue.retain(|action| !matches!(action,
                DashAction::FetchSegment { role: DashTrackRole::Primary, number: n, .. } if *n == number
            ));
        }
        true
    }

    fn supersede_pending_layer(&mut self) -> DashClientResult<()> {
        self.reject_uncommitted_probe()?;
        if !self.adopt_accepted_probe(None) {
            self.pending_layer = None;
        }
        Ok(())
    }

    pub(super) fn commit_accepted_probe(&mut self, number: u64) {
        self.adopt_accepted_probe(Some(number));
    }

    pub(super) fn retry_layer_after_progress(&mut self) -> DashClientResult<()> {
        let Some(PendingLayer::AfterPrimary(layer)) = &self.pending_layer else {
            return Ok(());
        };
        let layer = layer.clone();
        let waiting_reload = matches!(self.queue.front(), Some(DashAction::WaitThenReload { .. }));
        let can_advance = self
            .last_mpd
            .as_ref()
            .is_some_and(|(_, mpd, _)| self.can_advance(mpd.periods.len()));
        if !self.static_seen && (waiting_reload || (!self.has_queued_media() && !can_advance)) {
            self.pending_layer = Some(PendingLayer::AwaitManifest(layer));
            return Ok(());
        }
        self.pending_layer = None;
        // Recheck the best-effort request against the new media cursor.
        self.apply_layer_control(layer)
    }

    pub(super) fn retry_layer_on_period_advance(&mut self, url: &Url) -> DashClientResult<()> {
        self.retry_layer_after_progress()?;
        if matches!(self.pending_layer, Some(PendingLayer::AwaitManifest(_)))
            && self.has_queued_media()
            && !self.has_pending_retry()
            && !matches!(self.queue.front(), Some(DashAction::FetchManifest(_)))
        {
            self.queue
                .push_front(DashAction::FetchManifest(url.clone()));
        }
        Ok(())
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

    fn prepare_switch(
        &self,
        url: &Url,
        mpd: &Mpd,
        now_ms: i64,
        layer: Option<&str>,
    ) -> DashClientResult<(PeriodRefresh, SwitchCandidate)> {
        self.prepare_switch_at(url, mpd, now_ms, layer, self.period_refresh(mpd, now_ms))
    }

    fn prepare_switch_at(
        &self,
        url: &Url,
        mpd: &Mpd,
        now_ms: i64,
        layer: Option<&str>,
        refresh: PeriodRefresh,
    ) -> DashClientResult<(PeriodRefresh, SwitchCandidate)> {
        let refresh = self.validate_mpd_at_refresh(mpd, now_ms, layer, refresh)?;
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
                if self.require_complete
                    && let Some(number) = self.next_queued_primary_number()
                {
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
                // An exhausted active queue is normal at the live edge. Only
                // media past the retained cursor can justify a new decoder.
                candidate = if prepared.primary_plan.segments.is_empty() {
                    SwitchCandidate::NoContinuation
                } else {
                    SwitchCandidate::Ready(Box::new(prepared))
                };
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
    ) -> DashClientResult<LayerUpdate> {
        if matches!(self.pending_layer, Some(PendingLayer::Probing(_))) {
            if !self.adopt_accepted_probe(None) {
                let _ = self.reject_uncommitted_probe()?;
            }
            return Ok(LayerUpdate::Retain(None));
        }
        let Some(PendingLayer::AwaitManifest(layer)) = &self.pending_layer else {
            return Ok(LayerUpdate::Retain(None));
        };
        let layer = layer.clone();
        self.pending_layer = None;
        let (refresh, candidate) = match self.prepare_switch(url, mpd, now_ms, layer.as_deref()) {
            Ok(prepared) => prepared,
            Err(error) => return Ok(LayerUpdate::Retain(Some(error))),
        };
        match candidate {
            SwitchCandidate::NoContinuation => {
                if mpd.mpd_type == MpdType::Dynamic {
                    self.pending_layer = Some(PendingLayer::AwaitManifest(layer));
                } else if refresh.index + 1 < mpd.periods.len() {
                    self.pending_layer = Some(PendingLayer::AfterPrimary(layer));
                }
                Ok(LayerUpdate::Retain(None))
            }
            SwitchCandidate::Ready(candidate) => {
                self.apply_period_refresh(mpd, refresh)?;
                if self.manifest_url.is_none() {
                    self.manifest_url = Some(url.clone());
                }
                self.static_seen = mpd.mpd_type != MpdType::Dynamic;
                self.commit_or_probe(layer, *candidate, ProbeFallback::ReplanFromReload);
                Ok(LayerUpdate::Applied)
            }
            SwitchCandidate::SameRepresentation => {
                self.apply_period_refresh(mpd, refresh)?;
                if self.manifest_url.is_none() {
                    self.manifest_url = Some(url.clone());
                }
                self.preferred_layer = layer;
                self.schedule_mpd(url, mpd, now_ms)?;
                Ok(LayerUpdate::Applied)
            }
        }
    }

    pub(super) fn retry_pending_layer_on_manifest(
        &mut self,
        url: &Url,
        mpd: &Mpd,
        now_ms: i64,
        period_changed: bool,
        skipped_more: bool,
    ) -> DashClientResult<()> {
        let should_try = match &self.pending_layer {
            Some(PendingLayer::AfterPrimary(_)) => period_changed || skipped_more,
            Some(PendingLayer::AwaitManifest(_)) => period_changed,
            _ => false,
        };
        if !should_try {
            return Ok(());
        }
        let layer = match self.pending_layer.take() {
            Some(PendingLayer::AfterPrimary(layer) | PendingLayer::AwaitManifest(layer)) => layer,
            other => {
                self.pending_layer = other;
                return Ok(());
            }
        };
        let (_, candidate) =
            match self.prepare_switch_at(url, mpd, now_ms, layer.as_deref(), self.current_period())
            {
                Ok(prepared) => prepared,
                Err(error) => {
                    self.layer_failures.record("dash.refresh", &error);
                    return Ok(());
                }
            };
        match candidate {
            SwitchCandidate::NoContinuation => {
                if self.can_advance(mpd.periods.len()) && !self.has_queued_media() {
                    self.preferred_layer = layer;
                } else if mpd.mpd_type == MpdType::Dynamic {
                    self.pending_layer = Some(PendingLayer::AwaitManifest(layer));
                } else if self.active_period_idx + 1 < mpd.periods.len() {
                    self.pending_layer = Some(PendingLayer::AfterPrimary(layer));
                }
            }
            SwitchCandidate::Ready(candidate) => {
                self.commit_or_probe(layer, *candidate, ProbeFallback::RetainQueue);
            }
            SwitchCandidate::SameRepresentation => {
                self.preferred_layer = layer;
                self.schedule_mpd(url, mpd, now_ms)?;
            }
        }
        Ok(())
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
