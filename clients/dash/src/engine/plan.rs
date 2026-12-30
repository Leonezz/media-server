//! Validate selected tracks and build the request queue for a single Period.
use std::{collections::HashSet, time::Duration};

use dash_formats::{
    mpd::Mpd,
    types::{AdaptationSet, MpdType, Period, Representation},
};
use url::Url;

use super::{
    DashAction, DashPullEngine, DashPullMode, DashTrackRole, DashTrackState,
    MAX_MANIFEST_EXPANDED_SEGMENTS, MIN_RELOAD_FLOOR_SECS, TrackSchedule,
    period::PeriodRefresh,
    selection::{Selection, has_content_protection, select_representations_for},
    timeline::{
        MediaInterval, MediaTime, PeriodClock, PeriodOrigin, expand_available_segments,
        resolve_period_origin,
    },
};
use crate::errors::{DashClientError, DashClientResult, ManifestError};

mod track;

#[derive(Clone, Copy)]
pub(super) struct JoinAnchor(MediaTime);

impl JoinAnchor {
    fn from_interval(interval: MediaInterval) -> Self {
        Self(interval.start())
    }

    fn at_or_before(self, target: Self) -> bool {
        self.0.cmp_rational(target.0) != std::cmp::Ordering::Greater
    }
}

/// Candidate actions and the bounded schedule changes they depend on. No
/// demuxers or delivered media participate in preparation or rollback.
pub(super) struct PreparedPeriod {
    pub(super) primary: TrackSchedule,
    audio: Option<TrackSchedule>,
    pub(super) primary_plan: TrackSchedulePlan,
    audio_plan: Option<TrackSchedulePlan>,
    join_anchor: Option<JoinAnchor>,
    skipped: u64,
    reload_delay: Duration,
    remaining_budget: usize,
    period_count: usize,
}

impl PreparedPeriod {
    pub(super) fn covers_primary_boundary(&self, target: MediaTime) -> bool {
        let Some(DashAction::FetchSegment { number, .. }) = self.primary_plan.segments.first()
        else {
            return false;
        };
        self.primary
            .segment_intervals
            .get(number)
            .is_some_and(|iv| iv.covers(target))
    }
}

impl DashPullEngine {
    /// Validate all Periods, selected AdaptationSets, `<SegmentTimeline>` entries, and checked
    /// arithmetic against [`MAX_MANIFEST_EXPANDED_SEGMENTS`] upfront before mutating engine state.
    pub(super) fn validate_mpd_for_layer(
        &self,
        mpd: &Mpd,
        now_unix_ms: i64,
        preferred_layer: Option<&str>,
    ) -> DashClientResult<PeriodRefresh> {
        self.validate_mpd_at_refresh(
            mpd,
            now_unix_ms,
            preferred_layer,
            self.period_refresh(mpd, now_unix_ms),
        )
    }

    pub(super) fn validate_mpd_at_refresh(
        &self,
        mpd: &Mpd,
        now_unix_ms: i64,
        preferred_layer: Option<&str>,
        refresh: PeriodRefresh,
    ) -> DashClientResult<PeriodRefresh> {
        if mpd.periods.is_empty() {
            return Err(DashClientError::EmptyManifest);
        }
        let is_live = mpd.mpd_type == MpdType::Dynamic;
        let mut remaining_budget = MAX_MANIFEST_EXPANDED_SEGMENTS;
        let mut join_period = None;
        let active = refresh.active_index();
        let base_offset = refresh.offset_secs;
        let published = PeriodClock::last_published(mpd, now_unix_ms, base_offset, preferred_layer);
        if let Some(update) = mpd.minimum_update_period.and_then(|d| d.as_secs_f64()) {
            reload_delay(update)?;
        }
        for (period_idx, period) in mpd.periods.iter().enumerate() {
            let (primary, audio) = select_representations_for(period, preferred_layer)?;
            if !self.has_cenc_keys()
                && (has_content_protection(primary.aset, primary.rep)
                    || audio
                        .as_ref()
                        .is_some_and(|a| has_content_protection(a.aset, a.rep)))
            {
                return Err(DashClientError::EncryptedStream);
            }
            let prior_primary = (active == Some(period_idx))
                .then_some(self.primary.schedule.extent)
                .flatten();
            let clock = PeriodClock::new(mpd, period_idx, now_unix_ms, base_offset, published);
            let period_origin =
                resolve_period_origin(clock, &primary, audio.as_ref(), prior_primary);
            let mut primary_can_join = false;
            let mut audio_has_segments = audio.is_none();
            for (idx, selected) in [Some(&primary), audio.as_ref()]
                .into_iter()
                .flatten()
                .enumerate()
            {
                let role = if idx == 0 {
                    DashTrackRole::Primary
                } else {
                    DashTrackRole::Audio
                };
                self.manifest_codecs(role, selected.aset, selected.rep)?;
                let previous = if active != Some(period_idx) {
                    None
                } else if idx == 0 {
                    Some(&self.primary.schedule)
                } else {
                    self.audio.as_ref().map(|track| &track.schedule)
                };
                let tpl = &selected.template;
                selected.initialization()?;
                let ll = selected.chunked(self.mode, is_live);
                let window = expand_available_segments(
                    clock,
                    selected,
                    period_origin,
                    ll,
                    previous,
                    None,
                    &mut remaining_budget,
                )?;
                let can_join_period = clock
                    .elapsed
                    .map_or(!tpl.timeline.is_empty(), |elapsed| elapsed >= 0.0);
                let deferred =
                    !ll && tpl.availability_time_complete == Some(false) && !window.period_closed;
                if idx == 0 {
                    if is_live
                        && !self.primary.schedule.initial_sync_done
                        && can_join_period
                        && window.available.len() > usize::from(deferred)
                    {
                        primary_can_join = true;
                    }
                } else {
                    audio_has_segments =
                        can_join_period && window.available.len() > usize::from(deferred);
                }
            }
            if primary_can_join && (audio_has_segments || join_period.is_none()) {
                join_period = Some(period_idx);
            }
        }
        Ok(refresh.join(join_period))
    }

    pub(super) fn validate_layer_urls(
        &self,
        fetched_url: &Url,
        mpd: &Mpd,
        preferred_layer: Option<&str>,
    ) -> DashClientResult<()> {
        let check_target = |base: &Url, reference: &str| -> DashClientResult<()> {
            let url = join_preserving_query(base, reference)?;
            if let Some(scope) = &self.http_scope {
                scope.resolve(fetched_url, url.as_str())?;
            }
            Ok(())
        };
        for period in &mpd.periods {
            let (primary, audio) = select_representations_for(period, preferred_layer)?;
            for selected in [Some(&primary), audio.as_ref()].into_iter().flatten() {
                let Selection {
                    aset,
                    rep,
                    template: ref tpl,
                } = *selected;
                let base = resolve_representation_base_url(fetched_url, mpd, period, aset, rep)?;
                if let Some(init_rel) = selected.initialization()? {
                    check_target(&base, &init_rel)?;
                }
                if tpl.duration.is_some() || !tpl.timeline.is_empty() {
                    let sample_time = tpl
                        .timeline
                        .first()
                        .and_then(|e| e.t)
                        .unwrap_or_else(|| tpl.presentation_time_offset.unwrap_or(0));
                    let media_rel = selected.media(tpl.start_number, sample_time)?;
                    check_target(&base, &media_rel)?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn schedule_current_period(
        &mut self,
        fetched_url: &Url,
        mpd: &Mpd,
        now_unix_ms: i64,
    ) -> DashClientResult<()> {
        let prepared = self.prepare_period(
            fetched_url,
            mpd,
            now_unix_ms,
            self.preferred_layer.as_deref(),
            self.current_period(),
            self.mpd_remaining_budget,
        )?;
        self.commit_period(prepared);
        Ok(())
    }

    pub(super) fn prepare_period(
        &self,
        fetched_url: &Url,
        mpd: &Mpd,
        now_unix_ms: i64,
        preferred: Option<&str>,
        position: PeriodRefresh,
        mut remaining_budget: usize,
    ) -> DashClientResult<PreparedPeriod> {
        let is_live = mpd.mpd_type == MpdType::Dynamic;
        let require_complete = self.require_complete;
        let period_idx = position.index;
        let period = mpd
            .periods
            .get(period_idx)
            .ok_or(DashClientError::EmptyManifest)?;

        let (primary_source, audio_source) = select_representations_for(period, preferred)?;
        let base_offset = position.offset_secs;
        let published = PeriodClock::last_published(mpd, now_unix_ms, base_offset, preferred);
        let clock = PeriodClock::new(mpd, period_idx, now_unix_ms, base_offset, published);
        let clock_elapsed = clock.elapsed;
        let mut primary = self.primary.schedule.clone();
        let codecs = self.manifest_codecs(
            DashTrackRole::Primary,
            primary_source.aset,
            primary_source.rep,
        )?;
        if primary.codecs != codecs {
            // A live refresh can reuse a Representation ID and init URL.
            // Recheck the actual initialization before accepting new media.
            primary.committed_init_url = None;
            if primary.has_delivered_period_media() {
                primary.awaiting_video_keyframe = true;
                primary.progress.begin_video_switch();
            }
            primary.codecs = codecs;
        }
        let mut audio = self.audio.as_ref().map(|track| track.schedule.clone());
        let period_origin = resolve_period_origin(
            clock,
            &primary_source,
            audio_source.as_ref(),
            primary.extent,
        );
        let mut join_anchor = self.join_anchor;
        let mut skipped = 0;
        let continuing = primary.initial_sync_done;
        let mut context = PeriodPlan {
            mode: self.mode,
            require_complete,
            fetched_url,
            mpd,
            period_idx,
            clock,
            period_origin,
            join_anchor: &mut join_anchor,
            remaining_budget: &mut remaining_budget,
        };
        let primary_plan = context.track(DashTrackRole::Primary, &mut primary, &primary_source)?;
        let audio_plan = if let Some(ref source) = audio_source {
            let track = audio.get_or_insert_with(|| TrackSchedule {
                initial_sync_done: continuing && context.join_anchor.is_none(),
                ..Default::default()
            });
            Some(context.track(DashTrackRole::Audio, track, source)?)
        } else {
            if let Some(track) = audio.as_mut() {
                let pending = track.outstanding();
                if let Some((number, count)) = pending {
                    if require_complete {
                        return Err(DashClientError::MissingSegment { number });
                    }
                    skipped = count;
                }
                track.reset_for_new_period(pending.is_some());
                track.period_complete = true;
            }
            None
        };
        // A final static MPD can rebase a sliding window to Period time
        // zero while its media still uses the unchanged live tfdt clock.
        let final_window = !is_live
            && self
                .last_mpd
                .as_ref()
                .is_some_and(|(_, previous, _)| previous.mpd_type == MpdType::Dynamic);
        let keep_primary =
            final_window && primary.continue_final_clock(&self.primary.schedule, &primary_plan);
        let kept_audio = audio
            .as_mut()
            .zip(audio_plan.as_ref())
            .zip(self.audio.as_ref())
            .and_then(|((next, plan), old)| {
                (final_window && next.continue_final_clock(&old.schedule, plan)).then_some(next)
            });
        if let Some(next) = kept_audio {
            if !keep_primary {
                primary.align_output_to(next)?;
            }
        } else if keep_primary {
            if let Some((next, _)) = audio.as_mut().zip(audio_plan.as_ref()) {
                next.align_output_to(&primary)?;
            }
        } else {
            // The first delivered track pins the Period clock across refreshes
            // and representation changes, including independently packaged audio.
            let active_clock = std::iter::once(&self.primary)
                .chain(&self.audio)
                .map(|track| &track.schedule)
                .find(|track| track.extent.is_some() && track.has_delivered_period_media());
            align_period_clocks(
                active_clock,
                self.period_presentation_anchor_ns,
                &mut primary,
                audio_plan.is_some().then_some(audio.as_mut()).flatten(),
            )?;
        }
        skipped = skipped
            .saturating_add(primary_plan.skipped)
            .saturating_add(audio_plan.as_ref().map_or(0, |plan| plan.skipped));

        let any_ll_cte = primary_plan.ll_cte || audio_plan.as_ref().is_some_and(|plan| plan.ll_cte);
        let default_reload = if any_ll_cte {
            0.25
        } else {
            (primary_plan.target_seg_secs / 2.0).max(0.25)
        };
        let mut reload_secs = mpd
            .minimum_update_period
            .and_then(|d| d.as_secs_f64())
            .unwrap_or(default_reload)
            .max(MIN_RELOAD_FLOOR_SECS);
        if is_live
            && let Some(el) = clock_elapsed
            && el < 0.0
        {
            reload_secs = reload_secs.min((-el).max(MIN_RELOAD_FLOOR_SECS));
        }
        Ok(PreparedPeriod {
            primary,
            audio,
            primary_plan,
            audio_plan,
            join_anchor,
            skipped,
            reload_delay: reload_delay(reload_secs)?,
            remaining_budget,
            period_count: mpd.periods.len(),
        })
    }

    pub(super) fn commit_period(&mut self, plan: PreparedPeriod) {
        let PreparedPeriod {
            primary,
            audio,
            primary_plan,
            audio_plan,
            join_anchor,
            skipped,
            reload_delay,
            remaining_budget,
            period_count,
        } = plan;
        self.primary.commit_schedule(primary);
        if let Some(schedule) = audio {
            self.audio
                .get_or_insert_with(|| {
                    DashTrackState::new(self.purpose.dash_demux(self.demux_config.clone()))
                })
                .commit_schedule(schedule);
        }
        self.join_anchor = join_anchor;
        self.segments_skipped = self.segments_skipped.saturating_add(skipped);
        self.reload_delay = reload_delay;
        self.mpd_remaining_budget = remaining_budget;
        self.queue.clear();
        let has_media_segments = !primary_plan.segments.is_empty()
            || audio_plan
                .as_ref()
                .is_some_and(|ap| !ap.segments.is_empty());
        if !has_media_segments && self.can_advance(period_count) {
            return;
        }

        // Queue any required `FetchInit` actions before media segments.
        if let Some(init_url) = primary_plan.init_url {
            self.queue.push_back(DashAction::FetchInit {
                role: DashTrackRole::Primary,
                url: init_url,
            });
        }
        let mut audio_segments = Vec::new();
        if let Some(audio) = audio_plan {
            if let Some(url) = audio.init_url {
                self.queue.push_back(DashAction::FetchInit {
                    role: DashTrackRole::Audio,
                    url,
                });
            }
            audio_segments = audio.segments;
        }

        // Interleave complete segments first. Open CTE requests can block
        // waiting for the producer, so only issue them after both prefixes.
        let mut primary = primary_plan.segments.into_iter();
        let mut audio = audio_segments.into_iter();
        let mut trailing = Vec::new();
        for _ in 0..primary.len().max(audio.len()) {
            for action in [primary.next(), audio.next()].into_iter().flatten() {
                if matches!(action, DashAction::FetchSegment { chunked: true, .. }) {
                    trailing.push(action);
                } else {
                    self.queue.push_back(action);
                }
            }
        }
        self.queue.extend(trailing);

        let is_last_period = self.active_period_idx + 1 >= period_count;
        if self.static_seen && is_last_period && !self.queue.is_empty() {
            self.queue.push_back(DashAction::Finished);
        } else if !self.static_seen
            && let Some(ref base_manifest) = self.manifest_url
            && self
                .queue
                .back()
                .is_some_and(|a| matches!(a, DashAction::FetchSegment { chunked: true, .. }))
        {
            // Once an active CTE segment completes at EOF, refresh the MPD once for the next msn.
            self.queue
                .push_back(DashAction::FetchManifest(base_manifest.clone()));
        }
    }
}

fn align_period_clocks(
    active: Option<&TrackSchedule>,
    period_anchor_ns: Option<i128>,
    primary: &mut TrackSchedule,
    audio: Option<&mut TrackSchedule>,
) -> DashClientResult<()> {
    let shift_to =
        |anchor_ns: i128, local: super::timeline::TrackExtent| {
            anchor_ns.checked_sub(local.self_origin().as_ns()).ok_or(
                DashClientError::InvalidManifest(ManifestError::TimeShiftOverflow),
            )
        };
    if let Some(active) = active {
        primary.align_output_to(active)?;
        if let Some(audio) = audio {
            audio.align_output_to(active)?;
        }
    } else if let Some(anchor_ns) = period_anchor_ns {
        if let Some(local) = primary.extent {
            primary.timestamp_shift_ns = shift_to(anchor_ns, local)?;
        }
        if let Some(audio) = audio
            && let Some(local) = audio.extent
        {
            audio.timestamp_shift_ns = shift_to(anchor_ns, local)?;
        }
    } else if let Some(audio) = audio {
        audio.align_output_to(primary)?;
    }
    Ok(())
}

fn reload_delay(seconds: f64) -> DashClientResult<Duration> {
    httpfmp4_client::segmented::reload_duration(seconds).ok_or(DashClientError::InvalidManifest(
        ManifestError::ReloadOverflow,
    ))
}

pub(super) struct TrackSchedulePlan {
    skipped: u64,
    pub(super) init_url: Option<Url>,
    pub(super) segments: Vec<DashAction>,
    ll_cte: bool,
    target_seg_secs: f64,
}

struct PeriodPlan<'a> {
    mode: DashPullMode,
    require_complete: bool,
    fetched_url: &'a Url,
    mpd: &'a Mpd,
    period_idx: usize,
    clock: PeriodClock,
    period_origin: PeriodOrigin,
    join_anchor: &'a mut Option<JoinAnchor>,
    remaining_budget: &'a mut usize,
}

pub(super) fn resolve_representation_base_url(
    fetched_url: &Url,
    mpd: &Mpd,
    period: &Period,
    aset: &AdaptationSet,
    rep: &Representation,
) -> DashClientResult<Url> {
    let mut base = fetched_url.clone();
    if let Some(ref b) = mpd.base_url {
        base = join_preserving_query(&base, b)?;
    }
    if let Some(ref b) = period.base_url {
        base = join_preserving_query(&base, b)?;
    }
    if let Some(ref b) = aset.base_url {
        base = join_preserving_query(&base, b)?;
    }
    if let Some(ref b) = rep.base_url {
        base = join_preserving_query(&base, b)?;
    }
    Ok(base)
}

fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.host() == b.host()
        && a.port_or_known_default() == b.port_or_known_default()
}

#[track_caller]
pub(super) fn join_preserving_query(base: &Url, rel: &str) -> DashClientResult<Url> {
    let mut joined = base.join(rel)?;
    if base.query().is_none() || !same_origin(base, &joined) {
        return Ok(joined);
    }
    let existing_keys: HashSet<String> =
        joined.query_pairs().map(|(k, _)| k.into_owned()).collect();
    let inherited: Vec<(String, String)> = base
        .query_pairs()
        .filter(|(k, _)| !existing_keys.contains(k.as_ref()))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if !inherited.is_empty() {
        let mut pairs: Vec<(String, String)> = joined
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        pairs.extend(inherited);
        let mut qp = joined.query_pairs_mut();
        qp.clear();
        for (k, v) in pairs {
            qp.append_pair(&k, &v);
        }
    }
    Ok(joined)
}
