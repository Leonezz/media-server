//! Sans-I/O MPEG-DASH & LL-DASH CTE pull scheduler + fMP4/CMAF demux engine with `WireTap`.

use std::{
    collections::{HashSet, VecDeque},
    time::{Duration, Instant},
};

use client_utils::{sink::SequencedMediaFrame, tap::WireTap};
use dash_formats::{
    mpd::Mpd,
    parser::parse_mpd,
    types::{AdaptationSet, ContentType, MpdType, Representation, SegmentTemplate},
};
use httpfmp4_client::engine::HttpFmp4DemuxEngine;
use mp4_adapter::{demux::Mp4FileInfo, live::Fmp4StreamDemuxConfig};
use url::Url;

use crate::errors::{DashClientError, DashClientResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DashPullMode {
    AutoLowLatency,
    StandardSegments,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DashAction {
    FetchManifest(Url),
    FetchInit(Url),
    FetchSegment {
        url: Url,
        number: u64,
        chunked: bool,
    },
    WaitThenReload {
        delay: Duration,
        url: Url,
    },
    Finished,
}

pub struct DashPullEngine {
    mode: DashPullMode,
    preferred_layer: Option<String>,
    demux: HttpFmp4DemuxEngine,

    manifest_url: Option<Url>,
    fetched_init_url: Option<String>,
    consumed_segments: HashSet<u64>,
    last_consumed_number: Option<u64>,
    queue: VecDeque<DashAction>,
    static_seen: bool,
    initial_sync_done: bool,
    reload_delay: Duration,

    manifests_fetched: u64,
    segments_fetched: u64,
    chunks_received: u64,
}

impl DashPullEngine {
    pub fn new(
        mode: DashPullMode,
        preferred_layer: Option<String>,
        demux_config: Fmp4StreamDemuxConfig,
    ) -> Self {
        Self {
            mode,
            preferred_layer,
            demux: HttpFmp4DemuxEngine::new(demux_config),
            manifest_url: None,
            fetched_init_url: None,
            consumed_segments: HashSet::new(),
            last_consumed_number: None,
            queue: VecDeque::new(),
            static_seen: false,
            initial_sync_done: false,
            reload_delay: Duration::from_millis(250),
            manifests_fetched: 0,
            segments_fetched: 0,
            chunks_received: 0,
        }
    }

    #[inline]
    pub fn file_info(&self) -> Option<&Mp4FileInfo> {
        self.demux.file_info()
    }
    #[inline]
    pub fn manifests_fetched(&self) -> u64 {
        self.manifests_fetched
    }
    #[inline]
    pub fn segments_fetched(&self) -> u64 {
        self.segments_fetched
    }
    #[inline]
    pub fn chunks_received(&self) -> u64 {
        self.chunks_received
    }
    #[inline]
    pub fn boxes_received(&self) -> u64 {
        self.demux.boxes_received()
    }
    #[inline]
    pub fn frames_emitted(&self) -> u64 {
        self.demux.frames_emitted()
    }
    #[inline]
    pub fn bytes_received(&self) -> u64 {
        self.demux.bytes_received()
    }
    #[inline]
    pub fn manifest_url(&self) -> Option<&Url> {
        self.manifest_url.as_ref()
    }

    /// Parse a fetched `.mpd` XML document and schedule the next fetch steps.
    pub fn ingest_manifest(
        &mut self,
        fetched_url: &Url,
        body: &str,
    ) -> DashClientResult<DashAction> {
        self.manifests_fetched += 1;
        if self.manifest_url.is_none() {
            self.manifest_url = Some(fetched_url.clone());
        }
        let mpd = parse_mpd(body)?;
        self.schedule_mpd(fetched_url, &mpd)?;
        Ok(self.next_action())
    }

    pub fn next_action(&mut self) -> DashAction {
        if let Some(next) = self.queue.pop_front() {
            return next;
        }
        if self.static_seen {
            return DashAction::Finished;
        }
        match &self.manifest_url {
            Some(url) => DashAction::WaitThenReload {
                delay: self.reload_delay,
                url: url.clone(),
            },
            None => DashAction::Finished,
        }
    }

    pub fn note_init_fetched(&mut self, bytes_len: usize) {
        let _ = bytes_len;
    }

    pub fn note_segment_fetched(&mut self, number: u64) {
        self.segments_fetched += 1;
        self.consumed_segments.insert(number);
        self.last_consumed_number =
            Some(self.last_consumed_number.map_or(number, |p| p.max(number)));
    }

    pub fn note_chunk_received(&mut self) {
        self.chunks_received += 1;
    }

    /// Recover gracefully when a segment returns HTTP 404 due to sliding-window eviction
    /// or early GOP transition: clear queued stale fetches and re-fetch manifest immediately.
    pub fn handle_missing_segment(&mut self) -> DashAction {
        self.queue.clear();
        match &self.manifest_url {
            Some(url) => DashAction::FetchManifest(url.clone()),
            None => DashAction::Finished,
        }
    }

    pub fn push_media_bytes<T: WireTap>(
        &mut self,
        chunk: &[u8],
        now: Instant,
        tap: &mut T,
        out: &mut Vec<SequencedMediaFrame>,
    ) -> DashClientResult<()> {
        self.demux
            .push_bytes(chunk, now, tap, out)
            .map_err(|err| match err {
                httpfmp4_client::errors::HttpFmp4ClientError::Mp4Adapter(e) => {
                    DashClientError::Mp4Adapter(e)
                }
                httpfmp4_client::errors::HttpFmp4ClientError::ClientUtils(e) => {
                    DashClientError::ClientUtils(e)
                }
                other => DashClientError::ClientUtils(
                    client_utils::errors::ClientUtilsError::HttpProtocol(other.to_string()),
                ),
            })
    }

    pub fn finish_eof(&self) -> DashClientResult<()> {
        self.demux.finish_eof().map_err(|err| match err {
            httpfmp4_client::errors::HttpFmp4ClientError::Mp4Adapter(e) => {
                DashClientError::Mp4Adapter(e)
            }
            httpfmp4_client::errors::HttpFmp4ClientError::ClientUtils(e) => {
                DashClientError::ClientUtils(e)
            }
            other => DashClientError::ClientUtils(
                client_utils::errors::ClientUtilsError::HttpProtocol(other.to_string()),
            ),
        })
    }

    fn select_representation<'a>(
        &self,
        mpd: &'a Mpd,
    ) -> DashClientResult<(Option<&'a str>, &'a AdaptationSet, &'a Representation)> {
        let period = mpd.periods.first().ok_or(DashClientError::EmptyManifest)?;
        let aset = period
            .adaptation_sets
            .iter()
            .find(|a| {
                matches!(
                    a.content_type,
                    Some(ContentType::Video) | Some(ContentType::Muxed)
                ) || a
                    .mime_type
                    .as_deref()
                    .is_some_and(|m| m.starts_with("video/"))
            })
            .or_else(|| period.adaptation_sets.first())
            .ok_or(DashClientError::EmptyManifest)?;
        if aset.representations.is_empty() {
            return Err(DashClientError::EmptyManifest);
        }

        let rep = if let Some(ref wanted) = self.preferred_layer {
            let needle = format!("layers/{wanted}/");
            aset.representations
                .iter()
                .find(|r| {
                    r.id == *wanted
                        || r.base_url
                            .as_deref()
                            .is_some_and(|u| u.contains(&needle) || u == *wanted)
                })
                .or_else(|| aset.representations.iter().max_by_key(|r| r.bandwidth))
                .unwrap_or(&aset.representations[0])
        } else {
            aset.representations
                .iter()
                .max_by_key(|r| r.bandwidth)
                .unwrap_or(&aset.representations[0])
        };
        Ok((period.base_url.as_deref(), aset, rep))
    }

    fn schedule_mpd(&mut self, fetched_url: &Url, mpd: &Mpd) -> DashClientResult<()> {
        self.queue.clear();
        let is_live = mpd.mpd_type == MpdType::Dynamic;
        self.static_seen = !is_live;

        let (period_base, aset, rep) = self.select_representation(mpd)?;
        let mut base = fetched_url.clone();
        if let Some(ref b) = mpd.base_url {
            base = base.join(b)?;
        }
        if let Some(b) = period_base {
            base = base.join(b)?;
        }
        if let Some(ref b) = aset.base_url {
            base = base.join(b)?;
        }
        if let Some(ref b) = rep.base_url {
            base = base.join(b)?;
        }

        let tpl = rep
            .segment_template
            .as_ref()
            .or(aset.segment_template.as_ref())
            .ok_or(DashClientError::MissingSegmentTemplate)?;

        if let Some(init_rel) = tpl.resolve_initialization(&rep.id)? {
            let init_url = base.join(&init_rel)?;
            if self.fetched_init_url.as_deref() != Some(init_url.as_str()) {
                self.queue
                    .push_back(DashAction::FetchInit(init_url.clone()));
                self.fetched_init_url = Some(init_url.into());
            }
        }

        let ll_cte = self.mode == DashPullMode::AutoLowLatency
            && is_live
            && tpl.availability_time_complete == Some(false);

        let min_update = mpd
            .minimum_update_period
            .map(|d| d.as_secs_f64())
            .unwrap_or(if ll_cte { 0.25 } else { 0.75 });
        self.reload_delay = Duration::from_secs_f64(min_update.clamp(0.15, 2.0));

        let mut available = expand_available_segments(mpd, tpl)?;
        if let Some(&(min_msn, _)) = available.first() {
            self.consumed_segments.retain(|&num| num >= min_msn);
        }
        if is_live && !ll_cte && tpl.availability_time_complete == Some(false) {
            // In standard non-CTE mode, avoid blocking on the still-active trailing CTE segment.
            available.pop();
        }

        let start_idx = if !self.initial_sync_done && is_live {
            if ll_cte {
                available.len().saturating_sub(1)
            } else {
                available.len().saturating_sub(2)
            }
        } else {
            0
        };

        let last_idx = available.len().saturating_sub(1);
        for (offset, (number, seg_time)) in available[start_idx..].iter().enumerate() {
            let abs_idx = start_idx + offset;
            let is_newer = self.last_consumed_number.is_none_or(|last| *number > last);
            if is_newer
                && !self.consumed_segments.contains(number)
                && let Some(media_rel) = tpl.resolve_media(&rep.id, *number, *seg_time)?
            {
                let seg_url = base.join(&media_rel)?;
                let chunked = ll_cte && abs_idx == last_idx;
                self.queue.push_back(DashAction::FetchSegment {
                    url: seg_url,
                    number: *number,
                    chunked,
                });
            }
        }

        if self.static_seen {
            self.queue.push_back(DashAction::Finished);
        } else if let Some(ref base_manifest) = self.manifest_url
            && ll_cte
            && self
                .queue
                .back()
                .is_some_and(|a| matches!(a, DashAction::FetchSegment { chunked: true, .. }))
        {
            // Once an active CTE segment completes at EOF, immediately refresh the MPD for next msn.
            self.queue
                .push_back(DashAction::FetchManifest(base_manifest.clone()));
        }

        self.initial_sync_done = true;
        Ok(())
    }
}

fn expand_available_segments(
    mpd: &Mpd,
    tpl: &SegmentTemplate,
) -> DashClientResult<Vec<(u64, Option<u64>)>> {
    if !tpl.timeline.is_empty() {
        let mut out = Vec::with_capacity(tpl.timeline.len());
        let mut num = tpl.start_number;
        let mut cur_t = None;
        for entry in &tpl.timeline {
            let t0 = entry.t.or(cur_t).unwrap_or(0);
            let repeat = entry.r.unwrap_or(0).max(0) as u64;
            for i in 0..=repeat {
                let seg_t = t0.saturating_add(i.saturating_mul(entry.d));
                out.push((num, Some(seg_t)));
                num = num.saturating_add(1);
            }
            cur_t = Some(t0.saturating_add((repeat + 1).saturating_mul(entry.d)));
        }
        return Ok(out);
    }

    let Some(dur) = tpl.duration.filter(|&d| d > 0) else {
        return Ok(Vec::new());
    };
    let Some(total_dur) = mpd.media_presentation_duration else {
        return Ok(vec![(tpl.start_number, Some(0))]);
    };
    let timescale = tpl.timescale.max(1) as f64;
    let count = ((total_dur.as_secs_f64() * timescale) / (dur as f64))
        .ceil()
        .max(1.0) as u64;
    let mut out = Vec::with_capacity(count as usize);
    for i in 0..count {
        out.push((tpl.start_number + i, Some(i.saturating_mul(dur))));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dash_engine_selects_representation_and_prunes_consumed_window() {
        let mut engine = DashPullEngine::new(
            DashPullMode::AutoLowLatency,
            Some("l".to_owned()),
            Fmp4StreamDemuxConfig::default(),
        );
        engine.note_segment_fetched(1);
        engine.note_segment_fetched(10);

        let url = Url::parse("http://127.0.0.1:8000/dash/v1/live/s/manifest.mpd").unwrap();
        let mpd = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic" profiles="urn:mpeg:dash:profile:isoff-live:2011" minBufferTime="PT0.5S" availabilityStartTime="2026-01-01T00:00:00Z" minimumUpdatePeriod="PT0.5S">
  <Period id="0" start="PT0S">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" initialization="init.mp4" media="seg_$Number$.m4s" startNumber="10" availabilityTimeComplete="false">
        <SegmentTimeline>
          <S t="10000" d="1000"/>
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="h" bandwidth="2000000" codecs="vp08">
        <BaseURL>layers/h/</BaseURL>
      </Representation>
      <Representation id="l" bandwidth="800000" codecs="vp08">
        <BaseURL>layers/l/</BaseURL>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;

        let first = engine.ingest_manifest(&url, mpd).unwrap();
        assert_eq!(
            first,
            DashAction::FetchInit(
                Url::parse("http://127.0.0.1:8000/dash/v1/live/s/layers/l/init.mp4").unwrap()
            )
        );
        assert!(!engine.consumed_segments.contains(&1));
        assert!(engine.consumed_segments.contains(&10));
    }
}
