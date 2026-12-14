//! In-memory sliding-window CMAF segment & LL-HLS partial-segment store.

use std::collections::{BTreeMap, VecDeque};

use hls_formats::{
    MediaPlaylist,
    types::{
        InitMap, MediaSegment, PartInf, PartialSegment, PreloadHint, PreloadHintType, ServerControl,
    },
};
use mp4_adapter::cmaf::{CmafInitSegment, CmafPart, CmafPartMeta, CmafSegment};
use tokio_util::bytes::Bytes;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CmafCursor {
    pub init_ready: bool,
    pub latest_msn: Option<u64>,
    pub latest_part: Option<(u64, u32)>,
    pub current_msn: u64,
    pub ended: bool,
    pub failed: bool,
}

#[derive(Debug)]
pub struct CmafWindow {
    window_segments: usize,
    part_window_segments: u64,
    pub init: Option<CmafInitSegment>,
    pub segments: VecDeque<CmafSegment>,
    pub part_cache: BTreeMap<(u64, u32), CmafPart>,
    pub current_parts: Vec<CmafPartMeta>,
    pub cursor: CmafCursor,
}

impl CmafWindow {
    pub fn new(window_segments: usize) -> Self {
        Self {
            window_segments: window_segments.max(2),
            part_window_segments: 3,
            init: None,
            segments: VecDeque::new(),
            part_cache: BTreeMap::new(),
            current_parts: Vec::new(),
            cursor: CmafCursor::default(),
        }
    }

    pub fn set_init(&mut self, init: CmafInitSegment) {
        self.init = Some(init);
        self.cursor.init_ready = true;
    }

    pub fn push_part(&mut self, part: CmafPart) {
        let key = (part.msn, part.part_index);
        self.current_parts.push(CmafPartMeta {
            part_index: part.part_index,
            duration_ns: part.duration_ns,
            independent: part.independent,
            size_bytes: part.bytes.len(),
        });
        self.part_cache.insert(key, part);
        self.cursor.latest_part = Some(key);
    }

    pub fn push_segment(&mut self, seg: CmafSegment) {
        let msn = seg.msn;
        self.current_parts.clear();
        self.segments.push_back(seg);
        while self.segments.len() > self.window_segments {
            self.segments.pop_front();
        }
        self.cursor.latest_msn = Some(msn);
        self.cursor.current_msn = msn + 1;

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

    pub fn render_hls_media_playlist(
        &self,
        configured_part_target_ns: u64,
        configured_target_seg_ns: u64,
    ) -> MediaPlaylist {
        let media_sequence = self
            .segments
            .front()
            .map_or(self.cursor.current_msn, |s| s.msn);

        let min_part_msn = self
            .cursor
            .current_msn
            .saturating_sub(self.part_window_segments);
        let mut max_seg_ns = configured_target_seg_ns;
        let mut max_part_ns = configured_part_target_ns;

        for seg in &self.segments {
            max_seg_ns = max_seg_ns.max(seg.duration_ns);
            if seg.msn >= min_part_msn {
                for p in &seg.parts {
                    max_part_ns = max_part_ns.max(p.duration_ns);
                }
            }
        }
        for p in &self.current_parts {
            max_part_ns = max_part_ns.max(p.duration_ns);
        }

        let target_duration = max_seg_ns.div_ceil(1_000_000_000).max(1);
        let part_target = ((max_part_ns as f64) / 1_000_000_000.0).max(0.05);
        let part_hold_back = part_target * 3.0;

        let init_map = InitMap {
            uri: "init.mp4".to_owned(),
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
                        uri: format!("part_{}_{}.m4s", seg.msn, p.part_index),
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
                uri: format!("seg_{}.m4s", seg.msn),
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
                uri: format!("part_{}_{}.m4s", self.cursor.current_msn, p.part_index),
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
                uri: format!("part_{}_{}.m4s", self.cursor.current_msn, next_part_idx),
                byte_range_start: None,
                byte_range_length: None,
            }]
        } else {
            Vec::new()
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
            independent_segments: true,
            server_control: Some(ServerControl {
                can_block_reload: !self.cursor.ended,
                part_hold_back: has_any_parts.then_some(part_hold_back),
                hold_back: None,
                can_skip_until: None,
            }),
            part_inf: (has_any_parts || !self.cursor.ended).then_some(PartInf { part_target }),
            init_map: if segments.is_empty() && self.init.is_some() {
                Some(init_map)
            } else {
                None
            },
            segments,
            trailing_parts,
            preload_hints,
            rendition_reports: Vec::new(),
            end_list: self.cursor.ended,
        }
    }
}
