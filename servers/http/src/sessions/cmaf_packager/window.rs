//! In-memory sliding-window CMAF segment, LL-HLS partial-segment, and LL-DASH snapshot store.

use std::{
    collections::{BTreeMap, VecDeque},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use tokio_util::bytes::Bytes;

use dash_formats::types::SegmentTimelineEntry;
use hls_formats::{
    playlist::MediaPlaylist,
    types::{
        InitMap, MediaSegment, PartInf, PartialSegment, PreloadHint, PreloadHintType, ServerControl,
    },
};
use mp4_adapter::{
    cmaf::{CmafInitSegment, CmafPart, CmafPartMeta, CmafSegment},
    mux::encode_styp_box,
};

#[derive(Debug, Clone)]
pub struct DashWindowSnapshot {
    pub init: CmafInitSegment,
    pub bandwidth_bps: u64,
    pub availability_start_unix_ms: i64,
    pub start_number: u64,
    pub timeline: Vec<SegmentTimelineEntry>,
    pub has_active_cte_segment: bool,
    pub all_segments_independent: bool,
    pub ended: bool,
    pub target_seg_ms: u64,
    pub part_target_ms: u64,
    pub window_duration_ms: u64,
    pub total_duration_ms: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CmafCursor {
    pub init_ready: bool,
    pub latest_msn: Option<u64>,
    pub latest_part: Option<(u64, u32)>,
    pub current_msn: u64,
    pub ended: bool,
    pub failed: bool,
    pub closed: bool,
}

#[derive(Debug)]
pub struct CmafWindow {
    window_segments: usize,
    part_window_segments: u64,
    latched_hls_target_duration: AtomicU64,
    max_observed_part_ns: u64,
    pub styp_bytes: Bytes,
    pub availability_start_unix_ms: i64,
    pub init: Option<CmafInitSegment>,
    pub segments: VecDeque<CmafSegment>,
    pub part_cache: BTreeMap<(u64, u32), CmafPart>,
    pub segment_part_counts: BTreeMap<u64, u32>,
    pub current_parts: Vec<CmafPartMeta>,
    pub cursor: CmafCursor,
}

#[inline]
const fn ns_to_ms_round(ns: u64) -> u64 {
    ns.saturating_add(500_000) / 1_000_000
}

impl CmafWindow {
    pub fn new(window_segments: usize) -> Self {
        debug_assert!((2..=128).contains(&window_segments));
        Self {
            window_segments,
            part_window_segments: 3,
            latched_hls_target_duration: AtomicU64::new(0),
            max_observed_part_ns: 0,
            styp_bytes: encode_styp_box().unwrap_or_default(),
            availability_start_unix_ms: now_unix_ms(),
            init: None,
            segments: VecDeque::new(),
            part_cache: BTreeMap::new(),
            segment_part_counts: BTreeMap::new(),
            current_parts: Vec::new(),
            cursor: CmafCursor::default(),
        }
    }

    pub fn set_init(&mut self, init: CmafInitSegment) {
        if self.segments.is_empty() && self.current_parts.is_empty() {
            self.availability_start_unix_ms = now_unix_ms();
        }
        self.init = Some(init);
        self.cursor.init_ready = true;
    }

    pub fn push_part(&mut self, part: CmafPart) {
        let key = (part.msn, part.part_index);
        self.max_observed_part_ns = self.max_observed_part_ns.max(part.duration_ns);
        self.current_parts.push(CmafPartMeta {
            part_index: part.part_index,
            duration_ns: part.duration_ns,
            independent: part.independent,
            size_bytes: part.bytes.len(),
        });
        let completed_end_ns = self
            .segments
            .back()
            .map_or(0, |s| s.start_ns.saturating_add(s.duration_ns));
        let active_ns: u64 = self.current_parts.iter().map(|p| p.duration_ns).sum();
        let emitted_ms = ns_to_ms_round(completed_end_ns.saturating_add(active_ns));
        let max_ast = now_unix_ms().saturating_sub(i64::try_from(emitted_ms).unwrap_or(i64::MAX));
        if self.availability_start_unix_ms > max_ast {
            self.availability_start_unix_ms = max_ast;
        }
        self.part_cache.insert(key, part);
        self.cursor.latest_part = Some(key);
    }

    pub fn push_segment(&mut self, seg: CmafSegment) {
        let msn = seg.msn;
        let part_count = seg.parts.len() as u32;
        for p in &seg.parts {
            self.max_observed_part_ns = self.max_observed_part_ns.max(p.duration_ns);
        }
        let end_ms = ns_to_ms_round(seg.start_ns.saturating_add(seg.duration_ns));
        let max_ast = now_unix_ms().saturating_sub(i64::try_from(end_ms).unwrap_or(i64::MAX));
        if self.availability_start_unix_ms > max_ast {
            self.availability_start_unix_ms = max_ast;
        }
        self.current_parts.clear();
        self.segments.push_back(seg);
        while self.segments.len() > self.window_segments {
            self.segments.pop_front();
        }
        self.cursor.latest_msn = Some(msn);
        self.cursor.current_msn = msn + 1;

        self.segment_part_counts.insert(msn, part_count);
        let max_retained_counts = (self.window_segments as u64)
            .saturating_mul(2)
            .max(self.part_window_segments + 2);
        let min_count_msn = msn.saturating_sub(max_retained_counts);
        self.segment_part_counts.retain(|&k, _| k >= min_count_msn);

        let min_part_msn = msn.saturating_sub(self.part_window_segments);
        self.part_cache
            .retain(|&(p_msn, _), _| p_msn >= min_part_msn);
    }

    pub fn mark_ended(&mut self) {
        self.cursor.ended = true;
    }

    pub fn mark_failed(&mut self) {
        self.cursor.failed = true;
    }

    pub fn mark_closed(&mut self) {
        self.cursor.closed = true;
    }

    /// Returns `true` only when every retained segment (and the first part of any in-progress
    /// active segment) begins with an independent random-access point (SAP type 1).
    pub fn all_segments_independent(&self) -> bool {
        self.segments.iter().all(|s| s.independent)
            && self.current_parts.first().is_none_or(|p| p.independent)
    }

    #[inline]
    pub fn finalized_part_count(&self, msn: u64) -> Option<u32> {
        self.segment_part_counts.get(&msn).copied()
    }

    pub fn estimated_bandwidth_bps(&self) -> u64 {
        let mut total_bytes = 0u64;
        let mut total_ns = 0u64;
        for seg in &self.segments {
            total_bytes = total_bytes.saturating_add(seg.bytes.len() as u64);
            total_ns = total_ns.saturating_add(seg.duration_ns);
        }
        if total_ns == 0 {
            for part in self.part_cache.values() {
                total_bytes = total_bytes.saturating_add(part.raw_moof_mdat.len() as u64);
                total_ns = total_ns.saturating_add(part.duration_ns);
            }
        }
        if total_ns == 0 || total_bytes == 0 {
            return 1_500_000;
        }
        let bps = (u128::from(total_bytes) * 8 * 1_000_000_000) / u128::from(total_ns);
        u64::try_from(bps).unwrap_or(u64::MAX).max(100_000)
    }

    pub fn get_segment_bytes(&self, msn: u64) -> Option<Bytes> {
        self.segments
            .iter()
            .find(|seg| seg.msn == msn)
            .map(|seg| seg.bytes.clone())
    }

    pub fn get_part_bytes(&self, msn: u64, part_index: u32) -> Option<Bytes> {
        self.part_cache
            .get(&(msn, part_index))
            .map(|p| p.bytes.clone())
    }

    pub fn get_part_raw_moof_mdat(&self, msn: u64, part_index: u32) -> Option<Bytes> {
        self.part_cache
            .get(&(msn, part_index))
            .map(|p| p.raw_moof_mdat.clone())
    }

    pub fn dash_snapshot(
        &self,
        configured_target_seg_ns: u64,
        configured_part_target_ns: u64,
    ) -> Option<DashWindowSnapshot> {
        let init = self.init.clone()?;
        let has_active_cte_segment = !self.cursor.ended && !self.current_parts.is_empty();
        if self.segments.is_empty() && !has_active_cte_segment {
            return None;
        }

        let start_number = self
            .segments
            .front()
            .map_or(self.cursor.current_msn, |s| s.msn);
        let target_seg_ms = (configured_target_seg_ns / 1_000_000).max(1);
        let part_target_ms = (configured_part_target_ns / 1_000_000).max(1);

        let mut timeline = Vec::with_capacity(self.segments.len() + 1);
        let mut window_duration_ms = 0u64;
        let mut prev_end_ms = self
            .segments
            .front()
            .map_or(0, |first| ns_to_ms_round(first.start_ns));

        for seg in &self.segments {
            let raw_end_ms = ns_to_ms_round(seg.start_ns.saturating_add(seg.duration_ns));
            let end_ms = raw_end_ms.max(prev_end_ms.saturating_add(1));
            let d_ms = end_ms - prev_end_ms;
            window_duration_ms = window_duration_ms.saturating_add(d_ms);
            timeline.push(SegmentTimelineEntry {
                t: Some(prev_end_ms),
                d: d_ms,
                r: None,
            });
            prev_end_ms = end_ms;
        }

        let total_duration_ms = if has_active_cte_segment {
            let active_parts_ns: u64 = self.current_parts.iter().map(|p| p.duration_ns).sum();
            let active_parts_ms = ns_to_ms_round(active_parts_ns);
            let d_ms = target_seg_ms.max(active_parts_ms).max(1);
            timeline.push(SegmentTimelineEntry {
                t: Some(prev_end_ms),
                d: d_ms,
                r: None,
            });
            window_duration_ms = window_duration_ms.saturating_add(d_ms);
            prev_end_ms.saturating_add(active_parts_ms.max(1))
        } else {
            prev_end_ms
        };

        let max_ast =
            now_unix_ms().saturating_sub(i64::try_from(total_duration_ms).unwrap_or(i64::MAX));
        let availability_start_unix_ms = self.availability_start_unix_ms.min(max_ast);

        Some(DashWindowSnapshot {
            init,
            bandwidth_bps: self.estimated_bandwidth_bps(),
            availability_start_unix_ms,
            start_number,
            timeline,
            has_active_cte_segment,
            all_segments_independent: self.all_segments_independent(),
            ended: self.cursor.ended,
            target_seg_ms,
            part_target_ms,
            window_duration_ms: window_duration_ms.max(1),
            total_duration_ms: total_duration_ms.max(1),
        })
    }

    pub fn render_hls_media_playlist(
        &self,
        configured_part_target_ns: u64,
        configured_target_seg_ns: u64,
        configured_max_seg_ns: u64,
        asset_prefix: &str,
        query_suffix: &str,
    ) -> MediaPlaylist {
        let media_sequence = self
            .segments
            .front()
            .map_or(self.cursor.current_msn, |s| s.msn);

        let min_part_msn = self
            .cursor
            .current_msn
            .saturating_sub(self.part_window_segments);
        let mut max_part_ns = configured_part_target_ns.max(self.max_observed_part_ns);

        for seg in &self.segments {
            if seg.msn >= min_part_msn {
                for p in &seg.parts {
                    max_part_ns = max_part_ns.max(p.duration_ns);
                }
            }
        }
        for p in &self.current_parts {
            max_part_ns = max_part_ns.max(p.duration_ns);
        }

        let existing_td = self.latched_hls_target_duration.load(Ordering::Acquire);
        let target_duration = if existing_td > 0 {
            existing_td
        } else {
            // RFC 8216 §6.2.1: `#EXT-X-TARGETDURATION` MUST remain constant for the lifetime of a
            // Media Playlist instance. Derive it upfront from the enforceable segment duration
            // ceiling (`max_segment_duration_ns` for video streams that may wait for IDR up to the
            // forced-cut ceiling; `min(target, max)` for audio-only streams cut at `target`).
            let has_video = self.init.as_ref().is_none_or(|i| i.has_video);
            let mut ceiling_ns = if has_video {
                if configured_max_seg_ns > 0 {
                    configured_max_seg_ns
                } else {
                    configured_target_seg_ns
                }
            } else if configured_max_seg_ns > 0 {
                configured_target_seg_ns.min(configured_max_seg_ns)
            } else {
                configured_target_seg_ns
            };
            for seg in &self.segments {
                ceiling_ns = ceiling_ns.max(seg.duration_ns);
            }
            let computed = ceiling_ns.div_ceil(1_000_000_000).max(1);
            match self.latched_hls_target_duration.compare_exchange(
                0,
                computed,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => computed,
                Err(latched) => latched,
            }
        };
        let part_target = ((max_part_ns as f64) / 1_000_000_000.0).max(0.05);
        let part_hold_back = part_target * 3.0;

        let init_map = InitMap {
            uri: format!("{asset_prefix}init.mp4{query_suffix}"),
            byte_range: None,
        };

        let mut segments = Vec::with_capacity(self.segments.len());
        let mut has_any_parts = !self.current_parts.is_empty();

        for (idx, seg) in self.segments.iter().enumerate() {
            let parts = if seg.msn >= min_part_msn {
                has_any_parts = has_any_parts || !seg.parts.is_empty();
                seg.parts
                    .iter()
                    .map(|p| PartialSegment {
                        uri: format!(
                            "{asset_prefix}part_{}_{}.m4s{query_suffix}",
                            seg.msn, p.part_index
                        ),
                        duration: (p.duration_ns as f64) / 1_000_000_000.0,
                        independent: p.independent,
                        byte_range: None,
                        gap: false,
                    })
                    .collect()
            } else {
                Vec::new()
            };

            segments.push(MediaSegment {
                sequence: seg.msn,
                duration: (seg.duration_ns as f64) / 1_000_000_000.0,
                title: None,
                uri: format!("{asset_prefix}seg_{}.m4s{query_suffix}", seg.msn),
                byte_range: None,
                discontinuity: false,
                program_date_time: None,
                init_map: if idx == 0 {
                    Some(init_map.clone())
                } else {
                    None
                },
                parts,
            });
        }

        let trailing_parts: Vec<PartialSegment> = self
            .current_parts
            .iter()
            .map(|p| PartialSegment {
                uri: format!(
                    "{asset_prefix}part_{}_{}.m4s{query_suffix}",
                    self.cursor.current_msn, p.part_index
                ),
                duration: (p.duration_ns as f64) / 1_000_000_000.0,
                independent: p.independent,
                byte_range: None,
                gap: false,
            })
            .collect();

        let preload_hints = if !self.cursor.ended {
            let next_part_idx = self.current_parts.len() as u32;
            vec![PreloadHint {
                hint_type: PreloadHintType::Part,
                uri: format!(
                    "{asset_prefix}part_{}_{}.m4s{query_suffix}",
                    self.cursor.current_msn, next_part_idx
                ),
                byte_range_start: None,
                byte_range_length: None,
            }]
        } else {
            Vec::new()
        };

        let include_ll_parts = has_any_parts || !self.cursor.ended;
        let part_inf = include_ll_parts.then_some(PartInf { part_target });
        let server_control = if self.cursor.ended && !has_any_parts {
            None
        } else {
            Some(ServerControl {
                can_block_reload: !self.cursor.ended,
                part_hold_back: part_inf.is_some().then_some(part_hold_back),
                hold_back: Some((target_duration as f64) * 3.0),
                can_skip_until: None,
            })
        };

        MediaPlaylist {
            version: Some(if has_any_parts || !preload_hints.is_empty() {
                9
            } else {
                7
            }),
            target_duration,
            media_sequence,
            discontinuity_sequence: None,
            playlist_type: None,
            independent_segments: self.all_segments_independent(),
            server_control,
            part_inf,
            skip: None,
            init_map: if segments.is_empty() && self.init.is_some() {
                Some(init_map)
            } else {
                None
            },
            segments,
            trailing_init_map: None,
            trailing_parts,
            preload_hints,
            rendition_reports: Vec::new(),
            end_list: self.cursor.ended,
        }
    }
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}
