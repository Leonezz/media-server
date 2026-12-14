//! Sans-I/O HLS & Low-Latency HLS pull scheduler + fMP4/CMAF demux engine with `WireTap`.

use std::{
    collections::{HashSet, VecDeque},
    time::{Duration, Instant},
};

use client_utils::{
    sink::SequencedMediaFrame,
    tap::{TapDir, TapEvent, TapQosEvent, TapSequencer, TapTransportKind, TapUnitId, WireTap},
};
use hls_formats::{
    parser::parse_playlist,
    playlist::{HlsPlaylist, MasterPlaylist, MediaPlaylist},
    types::{PreloadHintType, VariantStream},
};
use media_core::MediaFrame;
use mp4_adapter::{
    demux::Mp4FileInfo,
    live::{Fmp4StreamDemuxConfig, Fmp4StreamDemuxEngine},
};
use smallvec::SmallVec;
use tokio_util::bytes::Bytes;
use url::Url;

use crate::errors::{HlsClientError, HlsClientResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HlsPullMode {
    AutoLowLatency,
    StandardSegments,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HlsAction {
    FetchInit(Url),
    FetchPart { url: Url, msn: u64, part: u32 },
    FetchSegment { url: Url, msn: u64 },
    FetchPlaylist(Url),
    WaitThenReload { delay: Duration, url: Url },
    Finished,
}

pub struct HlsPullEngine {
    mode: HlsPullMode,
    preferred_layer: Option<String>,
    demux: Fmp4StreamDemuxEngine,
    sequencer: TapSequencer,
    raw_frames: Vec<MediaFrame>,

    media_url: Option<Url>,
    fetched_init_uri: Option<String>,
    consumed_segments: HashSet<u64>,
    consumed_parts: HashSet<(u64, u32)>,
    last_consumed_msn: Option<u64>,
    last_consumed_part: Option<(u64, u32)>,
    queue: VecDeque<HlsAction>,
    end_list_seen: bool,
    initial_sync_done: bool,

    playlists_fetched: u64,
    segments_fetched: u64,
    parts_fetched: u64,
    boxes_received: u64,
    frames_emitted: u64,
    bytes_received: u64,
}

impl HlsPullEngine {
    pub fn new(
        mode: HlsPullMode,
        preferred_layer: Option<String>,
        demux_config: Fmp4StreamDemuxConfig,
    ) -> Self {
        Self {
            mode,
            preferred_layer,
            demux: Fmp4StreamDemuxEngine::new(demux_config),
            sequencer: TapSequencer::new(),
            raw_frames: Vec::with_capacity(16),
            media_url: None,
            fetched_init_uri: None,
            consumed_segments: HashSet::new(),
            consumed_parts: HashSet::new(),
            last_consumed_msn: None,
            last_consumed_part: None,
            queue: VecDeque::new(),
            end_list_seen: false,
            initial_sync_done: false,
            playlists_fetched: 0,
            segments_fetched: 0,
            parts_fetched: 0,
            boxes_received: 0,
            frames_emitted: 0,
            bytes_received: 0,
        }
    }

    #[inline]
    pub fn file_info(&self) -> Option<&Mp4FileInfo> {
        self.demux.file_info()
    }
    #[inline]
    pub fn playlists_fetched(&self) -> u64 {
        self.playlists_fetched
    }
    #[inline]
    pub fn segments_fetched(&self) -> u64 {
        self.segments_fetched
    }
    #[inline]
    pub fn parts_fetched(&self) -> u64 {
        self.parts_fetched
    }
    #[inline]
    pub fn boxes_received(&self) -> u64 {
        self.boxes_received
    }
    #[inline]
    pub fn frames_emitted(&self) -> u64 {
        self.frames_emitted
    }
    #[inline]
    pub fn bytes_received(&self) -> u64 {
        self.bytes_received
    }
    #[inline]
    pub fn media_url(&self) -> Option<&Url> {
        self.media_url.as_ref()
    }

    /// Parse a fetched `.m3u8` response and schedule the next fetch steps.
    pub fn ingest_playlist(&mut self, fetched_url: &Url, body: &str) -> HlsClientResult<HlsAction> {
        self.playlists_fetched += 1;
        match parse_playlist(body)? {
            HlsPlaylist::Master(master) => {
                let variant = self.select_variant(&master)?;
                let resolved = fetched_url.join(&variant.uri)?;
                self.media_url = Some(resolved.clone());
                Ok(HlsAction::FetchPlaylist(resolved))
            }
            HlsPlaylist::Media(media) => {
                if self.media_url.is_none() {
                    self.media_url = Some(strip_hls_query(fetched_url));
                }
                self.schedule_media_playlist(fetched_url, &media)?;
                Ok(self.next_action_from_queue_or_reload(Some(&media)))
            }
        }
    }

    pub fn next_action(&mut self) -> HlsAction {
        self.next_action_from_queue_or_reload(None)
    }

    pub fn note_init_fetched(&mut self, bytes_len: usize) {
        let _ = bytes_len;
    }

    pub fn note_segment_fetched(&mut self, msn: u64) {
        self.segments_fetched += 1;
        self.consumed_segments.insert(msn);
        self.last_consumed_msn = Some(self.last_consumed_msn.map_or(msn, |prev| prev.max(msn)));
    }

    pub fn note_part_fetched(&mut self, msn: u64, part: u32) {
        self.parts_fetched += 1;
        self.consumed_parts.insert((msn, part));
        self.last_consumed_part = Some(match self.last_consumed_part {
            Some(prev) if prev > (msn, part) => prev,
            _ => (msn, part),
        });
    }

    /// Recover gracefully when a speculative/preloaded part returns HTTP 404 due to an early
    /// keyframe cut: drop remaining stale queued items and immediately re-fetch the playlist.
    pub fn handle_missing_part(&mut self) -> HlsAction {
        self.queue.clear();
        if let Some(ref base) = self.media_url {
            HlsAction::FetchPlaylist(base.clone())
        } else {
            HlsAction::Finished
        }
    }

    pub fn push_media_bytes<T: WireTap>(
        &mut self,
        chunk: &[u8],
        now: Instant,
        tap: &mut T,
        out: &mut Vec<SequencedMediaFrame>,
    ) -> HlsClientResult<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        self.bytes_received += chunk.len() as u64;
        self.raw_frames.clear();

        let sequencer = &mut self.sequencer;
        let boxes_received = &mut self.boxes_received;
        let mut last_unit: Option<TapUnitId> = None;
        self.demux
            .push_bytes_with_boxes(chunk, &mut self.raw_frames, |fourcc, raw_box| {
                *boxes_received += 1;
                if T::ENABLED {
                    let id = sequencer.next_unit_id();
                    last_unit = Some(id);
                    tap.on_event(
                        now,
                        TapEvent::TransportUnit {
                            id,
                            direction: TapDir::Rx,
                            kind: TapTransportKind::IsobmffBox {
                                box_type: *fourcc.as_bytes(),
                            },
                            payload: Bytes::copy_from_slice(raw_box),
                        },
                    );
                }
            })?;

        for mut frame in self.raw_frames.drain(..) {
            frame.set_ingested_at(now);
            let frame_seq = self.sequencer.next_frame_seq();
            self.frames_emitted += 1;
            if T::ENABLED {
                let is_keyframe = frame.is_video_key_frame() || frame.is_sequence_header();
                let mut units = SmallVec::<[TapUnitId; 4]>::new();
                if let Some(id) = last_unit {
                    units.push(id);
                }
                tap.on_event(
                    now,
                    TapEvent::Qos(TapQosEvent::FrameLineage {
                        frame_seq,
                        units,
                        missing_fragments: 0,
                        is_keyframe,
                    }),
                );
            }
            out.push(SequencedMediaFrame {
                frame_seq,
                received_at: now,
                frame,
            });
        }

        Ok(())
    }

    pub fn finish_eof(&self) -> HlsClientResult<()> {
        self.demux.finish_eof()?;
        Ok(())
    }

    fn select_variant<'a>(&self, master: &'a MasterPlaylist) -> HlsClientResult<&'a VariantStream> {
        if master.variants.is_empty() {
            return Err(HlsClientError::NoVariants);
        }
        if let Some(ref wanted) = self.preferred_layer {
            let needle = format!("layers/{wanted}/");
            if let Some(found) = master
                .variants
                .iter()
                .find(|v| v.uri.contains(&needle) || v.uri == *wanted)
            {
                return Ok(found);
            }
        }
        Ok(master
            .variants
            .iter()
            .max_by_key(|v| v.bandwidth)
            .unwrap_or(&master.variants[0]))
    }

    fn schedule_media_playlist(
        &mut self,
        base_url: &Url,
        media: &MediaPlaylist,
    ) -> HlsClientResult<()> {
        self.queue.clear();
        self.end_list_seen = media.end_list;

        let init_map = media
            .init_map
            .as_ref()
            .or_else(|| media.segments.iter().find_map(|s| s.init_map.as_ref()));
        if let Some(map) = init_map
            && self.fetched_init_uri.as_deref() != Some(map.uri.as_str())
        {
            self.queue
                .push_back(HlsAction::FetchInit(base_url.join(&map.uri)?));
            self.fetched_init_uri = Some(map.uri.clone());
        }

        let use_ll = self.mode == HlsPullMode::AutoLowLatency
            && (!media.trailing_parts.is_empty()
                || media.segments.iter().any(|s| !s.parts.is_empty()));

        if use_ll {
            self.schedule_ll_parts(base_url, media)?;
        } else {
            self.schedule_segments(base_url, media)?;
        }

        if media.end_list {
            self.queue.push_back(HlsAction::Finished);
        } else if let Some(reload) = self.build_next_reload_action(media) {
            self.queue.push_back(reload);
        }

        self.initial_sync_done = true;
        Ok(())
    }

    fn schedule_ll_parts(&mut self, base_url: &Url, media: &MediaPlaylist) -> HlsClientResult<()> {
        let mut all_parts: Vec<(u64, u32, &str, bool)> = Vec::new();
        for seg in &media.segments {
            for (idx, p) in seg.parts.iter().enumerate() {
                all_parts.push((seg.sequence, idx as u32, &p.uri, p.independent));
            }
        }
        let trailing_msn = media
            .segments
            .last()
            .map_or(media.media_sequence, |s| s.sequence + 1);
        for (idx, p) in media.trailing_parts.iter().enumerate() {
            all_parts.push((trailing_msn, idx as u32, &p.uri, p.independent));
        }

        if !self.initial_sync_done {
            let start_pos = if media.end_list {
                0
            } else {
                // On live join, start from the newest independent part (IDR) so the decoder has a
                // clean random-access start, falling back to index 0 if none is marked.
                all_parts
                    .iter()
                    .rposition(|(_, _, _, indep)| *indep)
                    .unwrap_or(0)
            };
            for (msn, part, uri, _) in &all_parts[start_pos..] {
                if !self.consumed_parts.contains(&(*msn, *part)) {
                    self.queue.push_back(HlsAction::FetchPart {
                        url: base_url.join(uri)?,
                        msn: *msn,
                        part: *part,
                    });
                }
            }
            if all_parts.is_empty() {
                return self.schedule_segments(base_url, media);
            }
        } else {
            for (msn, part, uri, _) in all_parts {
                let is_newer = self
                    .last_consumed_part
                    .is_none_or(|last| (msn, part) > last);
                if is_newer && !self.consumed_parts.contains(&(msn, part)) {
                    self.queue.push_back(HlsAction::FetchPart {
                        url: base_url.join(uri)?,
                        msn,
                        part,
                    });
                }
            }
        }
        Ok(())
    }

    fn schedule_segments(&mut self, base_url: &Url, media: &MediaPlaylist) -> HlsClientResult<()> {
        let start_idx = if !self.initial_sync_done && !media.end_list && media.segments.len() > 2 {
            media.segments.len() - 2
        } else {
            0
        };
        for seg in &media.segments[start_idx..] {
            let is_newer = self
                .last_consumed_msn
                .is_none_or(|last| seg.sequence > last);
            if is_newer && !self.consumed_segments.contains(&seg.sequence) {
                self.queue.push_back(HlsAction::FetchSegment {
                    url: base_url.join(&seg.uri)?,
                    msn: seg.sequence,
                });
            }
        }
        Ok(())
    }

    fn build_next_reload_action(&self, media: &MediaPlaylist) -> Option<HlsAction> {
        let base = self.media_url.as_ref()?;
        let can_block = media.server_control.is_some_and(|sc| sc.can_block_reload);

        if self.mode == HlsPullMode::AutoLowLatency && can_block {
            if let Some(hint) = media
                .preload_hints
                .iter()
                .find(|h| h.hint_type == PreloadHintType::Part)
                && let Some((msn, part)) = parse_part_msn_part(&hint.uri)
            {
                return Some(HlsAction::FetchPlaylist(with_ll_hls_query(
                    base,
                    msn,
                    Some(part),
                )));
            }
            let trailing_msn = media
                .segments
                .last()
                .map_or(media.media_sequence, |s| s.sequence + 1);
            let next_part = media.trailing_parts.len() as u32;
            return Some(HlsAction::FetchPlaylist(with_ll_hls_query(
                base,
                trailing_msn,
                Some(next_part),
            )));
        }

        let delay = Duration::from_secs_f64((media.target_duration as f64 / 2.0).clamp(0.15, 2.0));
        Some(HlsAction::WaitThenReload {
            delay,
            url: base.clone(),
        })
    }

    fn next_action_from_queue_or_reload(&mut self, _media: Option<&MediaPlaylist>) -> HlsAction {
        if let Some(next) = self.queue.pop_front() {
            return next;
        }
        if self.end_list_seen {
            return HlsAction::Finished;
        }
        match &self.media_url {
            Some(url) => HlsAction::WaitThenReload {
                delay: Duration::from_millis(250),
                url: url.clone(),
            },
            None => HlsAction::Finished,
        }
    }
}

fn parse_part_msn_part(uri: &str) -> Option<(u64, u32)> {
    let file = uri.rsplit('/').next()?;
    let core = file.strip_prefix("part_")?.strip_suffix(".m4s")?;
    let (m, p) = core.split_once('_')?;
    Some((m.parse().ok()?, p.parse().ok()?))
}

fn strip_hls_query(url: &Url) -> Url {
    let mut cleaned = url.clone();
    let kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| !matches!(k.as_ref(), "_HLS_msn" | "_HLS_part" | "_HLS_skip"))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if kept.is_empty() {
        cleaned.set_query(None);
    } else {
        let mut pairs = cleaned.query_pairs_mut();
        pairs.clear();
        for (k, v) in kept {
            pairs.append_pair(&k, &v);
        }
    }
    cleaned
}

fn with_ll_hls_query(base: &Url, msn: u64, part: Option<u32>) -> Url {
    let mut url = strip_hls_query(base);
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("_HLS_msn", &msn.to_string());
        if let Some(p) = part {
            pairs.append_pair("_HLS_part", &p.to_string());
        }
    }
    url
}
