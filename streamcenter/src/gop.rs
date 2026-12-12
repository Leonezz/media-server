use crate::errors::StreamCenterResult;
use codec_common::{
    FrameType,
    audio::{AudioConfig, AudioFormat},
    video::VideoConfig,
};
pub use media_core::MediaFrame;
use std::collections::VecDeque;

#[derive(Debug)]
pub struct Gop {
    pub media_frames: VecDeque<MediaFrame>,
    video_tag_cnt: usize,
    audio_tag_cnt: usize,
    meta_tag_cnt: usize,
    first_video_dts_nano: u64,
    last_video_dts_nano: u64,
}

impl Gop {
    pub fn new() -> Self {
        Self {
            media_frames: VecDeque::new(),
            video_tag_cnt: 0,
            audio_tag_cnt: 0,
            meta_tag_cnt: 0,
            first_video_dts_nano: 0,
            last_video_dts_nano: 0,
        }
    }

    #[inline]
    pub fn pop_front(&mut self) -> Option<MediaFrame> {
        let dropped = self.media_frames.pop_front();
        if let Some(frame) = dropped.as_ref() {
            if frame.is_audio() {
                self.audio_tag_cnt -= 1;
            } else if frame.is_video() {
                self.video_tag_cnt -= 1;
            }
        }
        self.first_video_dts_nano = self
            .media_frames
            .front()
            .map(|v| v.get_decode_timestamp_ns())
            .unwrap_or(0);
        self.last_video_dts_nano = self
            .media_frames
            .back()
            .map(|v| v.get_decode_timestamp_ns())
            .unwrap_or(0);

        dropped
    }

    #[inline]
    pub fn get_video_frame_cnt(&self) -> usize {
        self.video_tag_cnt
    }

    #[inline]
    pub fn get_audio_frame_cnt(&self) -> usize {
        self.audio_tag_cnt
    }

    #[inline]
    pub fn get_meta_frame_cnt(&self) -> usize {
        self.meta_tag_cnt
    }

    #[inline]
    pub fn get_first_video_dts_nano(&self) -> u64 {
        self.first_video_dts_nano
    }

    #[inline]
    pub fn get_last_video_dts_nano(&self) -> u64 {
        self.last_video_dts_nano
    }

    #[inline]
    pub fn get_last_video_frame_mut(&mut self) -> Option<&mut MediaFrame> {
        self.media_frames
            .iter_mut()
            .rev()
            .find(|frame| frame.is_video())
    }

    pub fn append_media_frame(&mut self, frame: MediaFrame) {
        match &frame {
            MediaFrame::VideoConfig { .. } => {
                self.video_tag_cnt += 1;
            }
            MediaFrame::Video { .. } => {
                self.video_tag_cnt += 1;
                if self.media_frames.is_empty() {
                    self.first_video_dts_nano = frame.get_decode_timestamp_ns();
                }
                self.last_video_dts_nano = frame.get_decode_timestamp_ns();
            }
            MediaFrame::Audio { .. } => self.audio_tag_cnt += 1,
            MediaFrame::AudioConfig { .. } => {
                self.audio_tag_cnt += 1;
            }
            MediaFrame::Metadata { .. } => self.meta_tag_cnt += 1,
        }

        self.media_frames.push_back(frame);
    }
}

impl Default for Gop {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug)]
pub struct GopQueue {
    pub video_config: Option<VideoConfig>, // video config
    pub audio_config: Option<(AudioConfig, AudioFormat)>, // audio config, audio format
    pub metadata_frame: Option<MediaFrame>,
    pub gops: VecDeque<Gop>,
    total_frame_cnt: u64,
    max_duration_ms: u64,
    max_frame_cnt: u64,
    dropped_gops_cnt: u64,
    dropped_video_cnt: u64,
    dropped_audio_cnt: u64,
    non_keyframe_drops_cnt: u64,
}

impl GopQueue {
    pub fn new(max_duration_ms: u64, max_frame_cnt: u64) -> Self {
        Self {
            video_config: None,
            audio_config: None,
            metadata_frame: None,
            gops: VecDeque::new(),
            max_duration_ms,
            max_frame_cnt,
            total_frame_cnt: 0,
            dropped_gops_cnt: 0,
            dropped_video_cnt: 0,
            dropped_audio_cnt: 0,
            non_keyframe_drops_cnt: 0,
        }
    }

    #[inline]
    pub fn get_gops_cnt(&self) -> usize {
        self.gops.len()
    }

    #[inline]
    pub fn get_dropped_gop_cnt(&self) -> u64 {
        self.dropped_gops_cnt
    }

    #[inline]
    pub fn get_dropped_video_cnt(&self) -> u64 {
        self.dropped_video_cnt
    }

    #[inline]
    pub fn get_dropped_audio_cnt(&self) -> u64 {
        self.dropped_audio_cnt
    }

    #[inline]
    pub fn get_non_keyframe_drops_cnt(&self) -> u64 {
        self.non_keyframe_drops_cnt
    }

    #[inline]
    pub fn current_gop_duration_ms(&self) -> f64 {
        self.gops.back().map_or(0.0, |gop| {
            let first = gop.get_first_video_dts_nano();
            let last = gop.get_last_video_dts_nano();
            if last > first {
                ((last - first) as f64) / 1_000_000.0
            } else {
                0.0
            }
        })
    }

    #[inline]
    fn accumulate_gops<'a, F>(&'a self, f: F) -> usize
    where
        F: Fn(&'a Gop) -> usize,
    {
        let mut result = 0;
        for gop in &self.gops {
            result += f(gop);
        }
        result
    }

    #[inline]
    pub fn get_video_frame_cnt(&self) -> usize {
        self.accumulate_gops(|gop| gop.get_video_frame_cnt())
    }

    #[inline]
    pub fn get_audio_frame_cut(&self) -> usize {
        self.accumulate_gops(|gop| gop.get_audio_frame_cnt())
    }

    #[inline]
    pub fn get_meta_frame_cnt(&self) -> usize {
        self.accumulate_gops(|gop| gop.get_meta_frame_cnt())
    }

    pub fn append_frame(&mut self, mut frame: MediaFrame) -> StreamCenterResult<()> {
        let span = tracing::trace_span!("gop cache append frame");
        let _enter = span.enter();

        if frame.is_video()
            && !frame.is_sequence_header()
            && !frame.is_video_key_frame()
            && self.get_video_frame_cnt() == 0
            && self.max_duration_ms != 0
            && self.max_frame_cnt != 0
        {
            tracing::warn!(
                "first video frame not key frame, dropping. frame codec id: {:?}, timestamp: {}",
                frame.video_codec_id(),
                frame.get_decode_timestamp_ns()
            );
            self.dropped_video_cnt += 1;
            self.non_keyframe_drops_cnt += 1;
            return Ok(());
        }
        let first_dts = self
            .gops
            .front()
            .map_or(0, |v| v.get_first_video_dts_nano());
        let last_dts = self.gops.back().map_or(0, |v| v.get_last_video_dts_nano());

        if (last_dts > first_dts
            && (last_dts - first_dts) >= self.max_duration_ms.checked_mul(1_000_000).unwrap())
            || self.total_frame_cnt >= self.max_frame_cnt
        {
            let span = tracing::trace_span!(
                "dopping gop",
                last_dts,
                first_dts,
                self.max_duration_ms,
                gops_cnt = self.gops.len(),
                self.total_frame_cnt,
                self.max_frame_cnt
            );
            let _enter = span.enter();
            let dropped = self.gops.pop_front();
            tracing::debug!(
                "dopping a whole gop, frame_cnt={}",
                dropped.as_ref().map_or(0, |v| v.get_meta_frame_cnt())
            );
            if let Some(gop) = dropped {
                self.dropped_gops_cnt += 1;
                self.dropped_video_cnt += gop.get_video_frame_cnt() as u64;
                self.dropped_audio_cnt += gop.get_audio_frame_cnt() as u64;
                self.total_frame_cnt -= gop.media_frames.len() as u64;
            }
        }

        let mut is_sequence_header = false;
        let mut is_video = false;
        match &mut frame {
            MediaFrame::Audio {
                frame_info: _,
                payload: _,
            } => {}
            MediaFrame::VideoConfig {
                timestamp_nano: _,
                config,
                ..
            } => {
                self.video_config = Some(*config.clone());
                is_sequence_header = true;
                tracing::info!("got video sh");
            }
            MediaFrame::AudioConfig {
                timestamp_nano: _,
                audio_format,
                config,
            } => {
                self.audio_config = Some((*config.clone(), *audio_format));
                is_sequence_header = true;
            }
            MediaFrame::Video {
                frame_info,
                payload: _,
            } => {
                is_video = true;
                if frame_info.frame_type == FrameType::KeyFrame {
                    self.gops.push_back(Gop::new());
                }
            }
            MediaFrame::Metadata {
                timestamp_nano: pts,
                metadata,
            } => {
                self.metadata_frame = Some(MediaFrame::Metadata {
                    timestamp_nano: *pts,
                    metadata: metadata.clone(),
                });
                is_sequence_header = true;
                tracing::info!("meta, pts: {}, data: {:?}", pts, metadata);
            }
        }

        if is_sequence_header {
            tracing::trace!("skip sequence header");
            return Ok(());
        }

        if self.gops.is_empty() && is_video {
            self.dropped_video_cnt += 1;
            return Ok(());
        }

        if self.gops.is_empty() {
            self.gops.push_back(Gop::new());
        }

        self.gops
            .back_mut()
            .expect("this cannot be empty")
            .append_media_frame(frame);
        self.total_frame_cnt += 1;

        Ok(())
    }
}
