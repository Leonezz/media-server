//! Select tracks and build the request queue for a single Period.
use super::{
    DashAction, DashPullEngine, DashPullMode, DashTrackRole, DashTrackState,
    MAX_MANIFEST_EXPANDED_SEGMENTS, MIN_RELOAD_FLOOR_SECS, TrackSchedule,
    timeline::expand_available_segments,
};
use crate::errors::{DashClientError, DashClientResult};
use dash_formats::{
    mpd::Mpd,
    types::{AdaptationSet, ContentType, MpdType, Period, Representation, SegmentTemplate},
};
use std::{collections::HashSet, time::Duration};
use url::Url;

impl DashPullEngine {
    /// Validate all Periods, selected AdaptationSets, `<SegmentTimeline>` entries, and checked
    /// arithmetic against [`MAX_MANIFEST_EXPANDED_SEGMENTS`] upfront before mutating engine state.
    pub(super) fn validate_mpd_for_layer(
        &self,
        mpd: &Mpd,
        now_unix_ms: i64,
        preferred_layer: Option<&str>,
    ) -> DashClientResult<Option<usize>> {
        if mpd.periods.is_empty() {
            return Err(DashClientError::EmptyManifest);
        }
        let is_live = mpd.mpd_type == MpdType::Dynamic;
        let mut remaining_budget = MAX_MANIFEST_EXPANDED_SEGMENTS;
        let mut join_period = None;
        if let Some(update) = mpd.minimum_update_period {
            reload_delay(update.as_secs_f64())?;
        }
        for (period_idx, period) in mpd.periods.iter().enumerate() {
            let (primary, audio) = select_representations_for(period, preferred_layer)?;
            for (idx, (aset, rep)) in std::iter::once(primary).chain(audio).enumerate() {
                let tpl = rep
                    .segment_template
                    .as_ref()
                    .or(aset.segment_template.as_ref())
                    .ok_or(DashClientError::MissingSegmentTemplate)?;
                tpl.resolve_initialization(&rep.id, Some(rep.bandwidth))?;
                let ll = self.mode == DashPullMode::AutoLowLatency
                    && is_live
                    && tpl.availability_time_complete == Some(false);
                let window = expand_available_segments(
                    mpd,
                    period_idx,
                    tpl,
                    ll,
                    None,
                    now_unix_ms,
                    &mut remaining_budget,
                )?;
                let can_join_period =
                    match super::timeline::period_elapsed_secs(mpd, period_idx, now_unix_ms) {
                        Some(elapsed) => elapsed >= 0.0,
                        None => !tpl.timeline.is_empty(),
                    };
                if idx == 0
                    && is_live
                    && !self.primary.schedule.initial_sync_done
                    && can_join_period
                {
                    let deferred = !ll
                        && tpl.availability_time_complete == Some(false)
                        && !super::timeline::period_closed(mpd, period_idx, now_unix_ms);
                    if window.available.len() > usize::from(deferred) {
                        join_period = Some(period_idx);
                    }
                }
            }
        }
        Ok(join_period)
    }

    pub(super) fn validate_layer_urls(
        &self,
        fetched_url: &Url,
        mpd: &Mpd,
        preferred_layer: Option<&str>,
    ) -> DashClientResult<()> {
        for period in &mpd.periods {
            let (primary, audio) = select_representations_for(period, preferred_layer)?;
            for (aset, rep) in std::iter::once(primary).chain(audio) {
                let base = resolve_representation_base_url(fetched_url, mpd, period, aset, rep)?;
                let tpl = rep
                    .segment_template
                    .as_ref()
                    .or(aset.segment_template.as_ref())
                    .ok_or(DashClientError::MissingSegmentTemplate)?;
                if let Some(init_rel) = tpl.resolve_initialization(&rep.id, Some(rep.bandwidth))? {
                    join_preserving_query(&base, &init_rel)?;
                }
                if tpl.duration.is_some() || !tpl.timeline.is_empty() {
                    let sample_time = tpl
                        .timeline
                        .first()
                        .and_then(|e| e.t)
                        .unwrap_or_else(|| tpl.presentation_time_offset.unwrap_or(0));
                    if let Some(media_rel) = tpl.resolve_media(
                        &rep.id,
                        Some(rep.bandwidth),
                        tpl.start_number,
                        Some(sample_time),
                    )? {
                        join_preserving_query(&base, &media_rel)?;
                    }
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
        remaining_budget: &mut usize,
    ) -> DashClientResult<()> {
        let is_live = mpd.mpd_type == MpdType::Dynamic;
        let require_complete = self.require_complete;
        let period_idx = self.active_period_idx;
        let period = mpd
            .periods
            .get(period_idx)
            .ok_or(DashClientError::EmptyManifest)?;

        let (primary, audio) = select_representations_for(period, self.preferred_layer.as_deref())?;
        let mut context = PeriodPlan {
            mode: self.mode,
            require_complete,
            fetched_url,
            mpd,
            period_idx,
            now_unix_ms,
            remaining_budget,
        };
        let continuing = self.primary.schedule.initial_sync_done;
        let primary_plan =
            context.track(DashTrackRole::Primary, &mut self.primary.schedule, primary)?;
        let audio_plan = if let Some(audio) = audio {
            let track = self.audio.get_or_insert_with(|| {
                let mut track = DashTrackState::new(self.demux_config.clone());
                track.schedule.initial_sync_done = continuing;
                track
            });
            Some(context.track(DashTrackRole::Audio, &mut track.schedule, audio)?)
        } else {
            if let Some(audio) = self.audio.as_mut() {
                let track = &mut audio.schedule;
                if let Some((number, count)) = track.outstanding() {
                    if require_complete {
                        return Err(DashClientError::MissingSegment { number });
                    }
                    self.segments_skipped = self.segments_skipped.saturating_add(count);
                }
                track.reset_for_new_period();
                track.covers_period = true;
            }
            None
        };
        self.segments_skipped = self
            .segments_skipped
            .saturating_add(primary_plan.skipped)
            .saturating_add(audio_plan.as_ref().map_or(0, |plan| plan.skipped));

        let any_ll_cte = primary_plan.ll_cte || audio_plan.as_ref().is_some_and(|plan| plan.ll_cte);
        let default_reload = if any_ll_cte {
            0.25
        } else {
            (primary_plan.target_seg_secs / 2.0).max(0.25)
        };
        let reload_secs = mpd
            .minimum_update_period
            .map(|d| d.as_secs_f64())
            .unwrap_or(default_reload)
            .max(MIN_RELOAD_FLOOR_SECS);
        self.reload_delay = reload_delay(reload_secs)?;

        let has_media_segments = !primary_plan.segments.is_empty()
            || audio_plan
                .as_ref()
                .is_some_and(|ap| !ap.segments.is_empty());
        if !has_media_segments && self.can_advance(mpd, now_unix_ms) {
            return Ok(());
        }

        // Queue any required `FetchInit` actions before media segments.
        if let Some(init_url) = primary_plan.init_url {
            self.queue.push_back(DashAction::FetchInit {
                role: DashTrackRole::Primary,
                url: init_url,
            });
        }
        if let Some(ref ap) = audio_plan
            && let Some(ref init_url) = ap.init_url
        {
            self.queue.push_back(DashAction::FetchInit {
                role: DashTrackRole::Audio,
                url: init_url.clone(),
            });
        }

        // Interleave non-CTE primary & audio segments in lockstep so A/V timestamps stay aligned,
        // then append any trailing CTE segment(s).
        match audio_plan {
            None => {
                for seg in primary_plan.segments {
                    self.queue.push_back(seg);
                }
            }
            Some(ap) => {
                let mut p_iter = primary_plan.segments.into_iter().peekable();
                let mut a_iter = ap.segments.into_iter().peekable();
                let mut trailing_cte = Vec::new();
                while p_iter.peek().is_some() || a_iter.peek().is_some() {
                    if let Some(seg) = p_iter.next() {
                        if matches!(seg, DashAction::FetchSegment { chunked: true, .. }) {
                            trailing_cte.push(seg);
                        } else {
                            self.queue.push_back(seg);
                        }
                    }
                    if let Some(seg) = a_iter.next() {
                        if matches!(seg, DashAction::FetchSegment { chunked: true, .. }) {
                            trailing_cte.push(seg);
                        } else {
                            self.queue.push_back(seg);
                        }
                    }
                }
                for seg in trailing_cte {
                    self.queue.push_back(seg);
                }
            }
        }

        let is_last_period = period_idx + 1 >= mpd.periods.len();
        if self.static_seen && is_last_period && !self.queue.is_empty() {
            self.queue.push_back(DashAction::Finished);
        } else if is_live
            && any_ll_cte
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

        Ok(())
    }
}

pub(super) type Selection<'a> = (&'a AdaptationSet, &'a Representation);

fn reload_delay(seconds: f64) -> DashClientResult<Duration> {
    httpfmp4_client::segmented::reload_duration(seconds).ok_or(DashClientError::InvalidManifest(
        "reload delay exceeds the timer range",
    ))
}

pub(super) fn select_representations_for<'a>(
    period: &'a Period,
    preferred_layer: Option<&str>,
) -> DashClientResult<(Selection<'a>, Option<Selection<'a>>)> {
    let primary_aset = period
        .adaptation_sets
        .iter()
        .find(|a| !a.representations.is_empty() && (is_muxed_aset(a) || is_video_aset(a)))
        .or_else(|| {
            period
                .adaptation_sets
                .iter()
                .find(|a| !a.representations.is_empty() && is_audio_aset(a))
        })
        .or_else(|| {
            period
                .adaptation_sets
                .iter()
                .find(|a| !a.representations.is_empty())
        })
        .ok_or(DashClientError::EmptyManifest)?;

    let primary_rep = pick_representation(primary_aset, preferred_layer);

    let audio_pair = if !is_muxed_aset(primary_aset) && !is_pure_audio_aset(primary_aset) {
        period
            .adaptation_sets
            .iter()
            .find(|a| {
                !std::ptr::eq(*a, primary_aset) && !a.representations.is_empty() && is_audio_aset(a)
            })
            .map(|aset| (aset, pick_representation(aset, None)))
    } else {
        None
    };

    Ok(((primary_aset, primary_rep), audio_pair))
}

struct TrackSchedulePlan {
    skipped: u64,
    init_url: Option<Url>,
    segments: Vec<DashAction>,
    ll_cte: bool,
    target_seg_secs: f64,
}

struct PeriodPlan<'a> {
    mode: DashPullMode,
    require_complete: bool,
    fetched_url: &'a Url,
    mpd: &'a Mpd,
    period_idx: usize,
    now_unix_ms: i64,
    remaining_budget: &'a mut usize,
}

impl PeriodPlan<'_> {
    fn track(
        &mut self,
        role: DashTrackRole,
        track: &mut TrackSchedule,
        (aset, rep): Selection<'_>,
    ) -> DashClientResult<TrackSchedulePlan> {
        let mut newly_skipped = 0;
        let Self {
            mode,
            require_complete,
            fetched_url,
            mpd,
            period_idx,
            now_unix_ms,
            ref mut remaining_budget,
        } = *self;
        let is_live = mpd.mpd_type == MpdType::Dynamic;
        let period = &mpd.periods[period_idx];

        let base = resolve_representation_base_url(fetched_url, mpd, period, aset, rep)?;

        let tpl = rep
            .segment_template
            .as_ref()
            .or(aset.segment_template.as_ref())
            .ok_or(DashClientError::MissingSegmentTemplate)?;

        let init_url =
            if let Some(init_rel) = tpl.resolve_initialization(&rep.id, Some(rep.bandwidth))? {
                let resolved = join_preserving_query(&base, &init_rel)?;
                if track.committed_init_url.as_ref() != Some(&resolved) {
                    Some(resolved)
                } else {
                    None
                }
            } else {
                None
            };

        let ll_cte = mode == DashPullMode::AutoLowLatency
            && is_live
            && tpl.availability_time_complete == Some(false);

        let target_seg_secs = estimate_target_seg_secs(tpl);
        let window = expand_available_segments(
            mpd,
            period_idx,
            tpl,
            ll_cte,
            track.last_consumed_number,
            now_unix_ms,
            remaining_budget,
        )?;

        let mut available = window.available;
        let has_video = !is_pure_audio_aset(aset);
        track.covers_period = window.covers_period;
        track.declared_through = track.declared_through.max(window.declared_through);
        if role == DashTrackRole::Primary
            && has_video
            && track
                .representation
                .as_ref()
                .is_some_and(|old| old != &rep.id)
        {
            track.awaiting_video_keyframe = true;
        }
        track.representation = Some(rep.id.clone());

        if track.initial_sync_done {
            // A continuation starts at the template's own first number.
            // Availability clipping may already have removed that prefix.
            track.next_expected_number.get_or_insert(tpl.start_number);
            let mut evicted_failed: Vec<u64> = track
                .missing_attempts
                .keys()
                .copied()
                .filter(|&num| !available.iter().any(|&(n, _)| n == num))
                .collect();
            evicted_failed.sort_unstable();

            let gap_start = available.first().and_then(|&(min_msn, _)| {
                track.next_expected_number.map(|exp| {
                    (
                        track
                            .last_consumed_number
                            .map_or(exp, |last| exp.max(last.saturating_add(1))),
                        min_msn,
                    )
                })
            });

            if require_complete {
                let mut earliest_missing = evicted_failed.first().copied();
                if let Some((start, min_msn)) = gap_start
                    && start < min_msn
                {
                    let mut accounted_above: Vec<u64> = track
                        .consumed_segments
                        .iter()
                        .copied()
                        .filter(|&m| m >= start && m < min_msn)
                        .collect();
                    accounted_above.sort_unstable();
                    if (accounted_above.len() as u64) < (min_msn - start) {
                        let mut candidate = start;
                        for &acc in &accounted_above {
                            if acc == candidate {
                                candidate += 1;
                            } else if acc > candidate {
                                break;
                            }
                        }
                        earliest_missing =
                            Some(earliest_missing.map_or(candidate, |e| e.min(candidate)));
                    }
                }
                if let Some(number) = earliest_missing {
                    return Err(DashClientError::MissingSegment { number });
                }
            } else {
                for num in evicted_failed {
                    track.missing_attempts.remove(&num);
                    track.consumed_segments.insert(num);
                    newly_skipped += 1;
                    track.awaiting_video_keyframe = has_video;
                }
                if let Some((start, min_msn)) = gap_start
                    && start < min_msn
                {
                    let accounted_in_gap = track
                        .consumed_segments
                        .iter()
                        .filter(|&&m| m >= start && m < min_msn)
                        .count() as u64;
                    let skipped_in_gap = (min_msn - start).saturating_sub(accounted_in_gap);
                    if skipped_in_gap > 0 {
                        newly_skipped += skipped_in_gap;
                        track.awaiting_video_keyframe = has_video;
                    }
                    track.advance_consumed_watermark_to(min_msn - 1);
                }
            }
        }

        if let Some(&(min_msn, _)) = available.first() {
            track.consumed_segments.retain(|&num| num >= min_msn);
            track.missing_attempts.retain(|&num, _| num >= min_msn);
        }

        let active = is_live && !super::timeline::period_closed(mpd, period_idx, now_unix_ms);
        if active && !ll_cte && tpl.availability_time_complete == Some(false) {
            // In standard non-CTE mode, avoid blocking on the still-active trailing CTE segment.
            available.pop();
        }

        let start_idx = if !track.initial_sync_done && is_live {
            if ll_cte {
                available.len().saturating_sub(1)
            } else {
                available.len().saturating_sub(2)
            }
        } else {
            0
        };

        let mut segments = Vec::new();
        let last_idx = available.len().saturating_sub(1);
        for (offset, (number, seg_time)) in available[start_idx..].iter().enumerate() {
            let abs_idx = start_idx + offset;
            let is_newer = track.last_consumed_number.is_none_or(|last| *number > last);
            if is_newer
                && !track.consumed_segments.contains(number)
                && let Some(media_rel) =
                    tpl.resolve_media(&rep.id, Some(rep.bandwidth), *number, *seg_time)?
            {
                let seg_url = join_preserving_query(&base, &media_rel)?;
                track.next_expected_number.get_or_insert(*number);
                track.declared_through = track.declared_through.max(Some(*number));
                let chunked = active && ll_cte && abs_idx == last_idx;
                segments.push(DashAction::FetchSegment {
                    role,
                    url: seg_url,
                    number: *number,
                    chunked,
                });
            }
        }

        if !available.is_empty() || !is_live {
            track.initial_sync_done = true;
        }
        Ok(TrackSchedulePlan {
            skipped: newly_skipped,
            init_url,
            segments,
            ll_cte,
            target_seg_secs,
        })
    }
}

fn is_muxed_aset(a: &AdaptationSet) -> bool {
    matches!(a.content_type, Some(ContentType::Muxed))
}

fn is_video_aset(a: &AdaptationSet) -> bool {
    matches!(a.content_type, Some(ContentType::Video))
        || a.mime_type
            .as_deref()
            .is_some_and(|m| m.starts_with("video/"))
        || a.representations.iter().any(|r| {
            r.mime_type
                .as_deref()
                .is_some_and(|m| m.starts_with("video/"))
                || r.width.is_some()
                || r.height.is_some()
        })
}

fn is_audio_aset(a: &AdaptationSet) -> bool {
    matches!(a.content_type, Some(ContentType::Audio))
        || a.mime_type
            .as_deref()
            .is_some_and(|m| m.starts_with("audio/"))
        || a.representations.iter().any(|r| {
            r.mime_type
                .as_deref()
                .is_some_and(|m| m.starts_with("audio/"))
                || r.audio_sampling_rate.is_some()
        })
}

fn is_pure_audio_aset(a: &AdaptationSet) -> bool {
    is_audio_aset(a) && !is_video_aset(a) && !is_muxed_aset(a)
}

fn pick_representation<'a>(aset: &'a AdaptationSet, preferred: Option<&str>) -> &'a Representation {
    if let Some(wanted) = preferred {
        let needle = format!("layers/{wanted}/");
        aset.representations
            .iter()
            .find(|r| {
                r.id == wanted
                    || r.base_url
                        .as_deref()
                        .is_some_and(|u| u.contains(&needle) || u == wanted)
            })
            .or_else(|| aset.representations.iter().max_by_key(|r| r.bandwidth))
            .unwrap_or(&aset.representations[0])
    } else {
        aset.representations
            .iter()
            .max_by_key(|r| r.bandwidth)
            .unwrap_or(&aset.representations[0])
    }
}

fn estimate_target_seg_secs(tpl: &SegmentTemplate) -> f64 {
    let ts = tpl.timescale.max(1) as f64;
    if let Some(dur) = tpl.duration.filter(|&d| d > 0) {
        return ((dur as f64) / ts).max(0.1);
    }
    if let Some(last) = tpl.timeline.last().filter(|e| e.d > 0) {
        return ((last.d as f64) / ts).max(0.1);
    }
    2.0
}

fn resolve_representation_base_url(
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

fn join_preserving_query(base: &Url, rel: &str) -> DashClientResult<Url> {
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
