use std::{collections::VecDeque, sync::Arc};

use codec_common::{
    audio::{AudioConfig, AudioFormat},
    video::VideoConfig,
};
pub use media_core::{CodedVideoTiming, MediaFrame};

/// Cache retention never determines whether an existing decoder can consume a frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CacheUpdate {
    Cached,
    NewConfig,
    Uncached,
}

/// Only coded frames live here. Config and metadata are stored once per cache.
#[derive(Debug, Default)]
struct Gop {
    media_frames: VecDeque<Arc<MediaFrame>>,
    bytes: usize,
    video_count: usize,
    timed_count: usize,
    first_video_dts_nano: u64,
    last_video_dts_nano: u64,
}

impl Gop {
    fn append(&mut self, frame: Arc<MediaFrame>) {
        self.bytes += frame.retained_bytes();
        if frame.is_video() {
            if self.video_count == 0 {
                self.first_video_dts_nano = frame.get_decode_timestamp_ns();
            }
            self.last_video_dts_nano = frame.get_decode_timestamp_ns();
            self.video_count += 1;
        } else if frame.is_timed_metadata() {
            self.timed_count += 1;
        }
        self.media_frames.push_back(frame);
    }
}

#[derive(Debug)]
pub struct GopQueue {
    pub video_config: Option<VideoConfig>, // video config
    pub audio_config: Option<(AudioConfig, AudioFormat)>, // audio config, audio format
    pub metadata_frame: Option<MediaFrame>,
    gops: VecDeque<Gop>,
    total_frame_cnt: u64,
    bytes: usize,
    header_bytes: [usize; 3],
    evicted_config: [bool; 2],
    // Unlike video_count, this survives cache eviction and decoder changes.
    seen_keyframe: bool,
    video_count: usize,
    timed_count: usize,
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
            bytes: 0,
            header_bytes: [0; 3],
            evicted_config: [false; 2],
            seen_keyframe: false,
            video_count: 0,
            timed_count: 0,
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

    /// Deltas omitted from replay. Existing live viewers may still receive them.
    #[inline]
    pub fn get_non_keyframe_drops_cnt(&self) -> u64 {
        self.non_keyframe_drops_cnt
    }

    #[inline]
    pub fn current_gop_duration_ms(&self) -> f64 {
        self.gops.back().map_or(0.0, |gop| {
            let first = gop.first_video_dts_nano;
            let last = gop.last_video_dts_nano;
            if last > first {
                ((last - first) as f64) / 1_000_000.0
            } else {
                0.0
            }
        })
    }

    pub fn get_video_frame_cnt(&self) -> usize {
        self.video_count
    }

    pub fn get_audio_frame_cnt(&self) -> usize {
        self.total_frame_cnt as usize - self.video_count - self.timed_count
    }

    pub(crate) fn audio_config_bytes(&self) -> usize {
        self.header_bytes[1]
    }
    pub(crate) fn video_config_bytes(&self) -> usize {
        self.header_bytes[2]
    }

    pub(crate) fn retained_bytes(&self) -> usize {
        self.bytes + self.header_bytes.iter().sum::<usize>()
    }

    pub(crate) fn changes_decoder(&self, frame: &MediaFrame) -> bool {
        match frame {
            MediaFrame::VideoConfig { config, .. } => self
                .video_config
                .as_ref()
                .is_none_or(|old| !old.same_decoder_config(config)),
            MediaFrame::AudioConfig {
                config,
                audio_format,
                ..
            } => self
                .audio_config
                .as_ref()
                .is_none_or(|(old, fmt)| fmt != audio_format || !old.same_stream_config(config)),
            _ => false,
        }
    }

    /// Keep only the compatible suffix of the affected track. An audio config change
    /// must not evict the current video GOP, and a layer change must preserve shared audio.
    fn invalidate(&mut self, video: bool) {
        self.metadata_frame = None;
        self.header_bytes[0] = 0;
        if video {
            self.video_count = 0;
        }
        for gop in &mut self.gops {
            let old = std::mem::take(gop);
            for frame in old.media_frames {
                let drop = (video && frame.is_video()) || (!video && frame.is_audio());
                if drop {
                    self.total_frame_cnt -= 1;
                    self.bytes -= frame.retained_bytes();
                } else {
                    gop.append(frame);
                }
            }
        }
        self.gops.retain(|g| !g.media_frames.is_empty());
    }

    pub(crate) fn oldest_dts(&self) -> Option<u64> {
        Some(
            self.gops
                .front()?
                .media_frames
                .front()?
                .get_decode_timestamp_ns(),
        )
    }

    pub(crate) fn lost_config(&self, video: bool) -> bool {
        self.evicted_config[usize::from(video)]
    }

    /// If even the headers overflow, keep other tracks usable. A late joiner
    /// must not consume coded frames until the missing config is available.
    pub(crate) fn evict_header(&mut self) -> bool {
        if self.metadata_frame.take().is_some() {
            self.header_bytes[0] = 0;
        } else if self.video_config.take().is_some() {
            self.header_bytes[2] = 0;
            self.evicted_config[1] = true;
        } else if self.audio_config.take().is_some() {
            self.header_bytes[1] = 0;
            self.evicted_config[0] = true;
        } else {
            return false;
        }
        true
    }

    pub(crate) fn evict_oldest(&mut self) {
        // Audio-only history rolls one frame at a time. A dependent video
        // suffix may only be evicted as a complete GOP.
        if self.gops[0].video_count == 0 {
            let gop = self.gops.front_mut().unwrap();
            let old = gop.media_frames.pop_front().unwrap();
            let size = old.retained_bytes();
            self.bytes -= size;
            gop.bytes -= size;
            self.total_frame_cnt -= 1;
            if old.is_timed_metadata() {
                gop.timed_count -= 1;
                self.timed_count -= 1;
            } else {
                self.dropped_audio_cnt += 1;
            }
            if gop.media_frames.is_empty() {
                self.gops.pop_front();
            }
        } else {
            let gop = self.gops.pop_front().unwrap();
            self.bytes -= gop.bytes;
            self.dropped_gops_cnt += 1;
            self.video_count -= gop.video_count;
            self.timed_count -= gop.timed_count;
            self.dropped_video_cnt += gop.video_count as u64;
            self.dropped_audio_cnt +=
                (gop.media_frames.len() - gop.video_count - gop.timed_count) as u64;
            self.total_frame_cnt -= gop.media_frames.len() as u64;
        }
    }

    /// Audio may have been delivered live before the first keyframe was
    /// available. Move its coincident suffix only inside the cache. Frozen
    /// replay cursors, publication sequences and global charges stay intact.
    fn start_first_gop(&mut self, key: Arc<MediaFrame>) {
        let dts = key.get_decode_timestamp_ns();
        let mut next = Gop::default();
        next.append(key);
        if let Some(prefix) = self.gops.back_mut() {
            let start = prefix
                .media_frames
                .iter()
                .rposition(|f| !f.is_audio() || f.get_decode_timestamp_ns() < dts)
                .map_or(0, |i| i + 1);
            if prefix
                .media_frames
                .get(start)
                .is_some_and(|f| f.get_decode_timestamp_ns() == dts)
            {
                for audio in prefix.media_frames.drain(start..) {
                    prefix.bytes -= audio.retained_bytes();
                    next.append(audio);
                }
                if prefix.media_frames.is_empty() {
                    self.gops.pop_back();
                }
            }
        }
        self.gops.push_back(next);
    }

    pub(crate) fn append_frame(&mut self, frame: MediaFrame) -> CacheUpdate {
        if frame.is_sequence_header() {
            if !self.changes_decoder(&frame) {
                return CacheUpdate::Cached;
            }
            // Keep the latest declaration for new subscribers, but preserve
            // the GOP: each coded picture already owns its actual snapshot.
            if let MediaFrame::VideoConfig { config, .. } = &frame
                && self
                    .video_config
                    .as_ref()
                    .is_some_and(|old| old.is_inband_update(config))
            {
                self.header_bytes[2] = frame.retained_bytes();
                self.video_config = Some((**config).clone());
                return CacheUpdate::Cached;
            }
            // Sequence headers are barriers. Retain metadata on the very first header.
            let video = frame.is_video();
            if (video && (self.video_config.is_some() || self.get_video_frame_cnt() > 0))
                || (!video && (self.audio_config.is_some() || self.get_audio_frame_cnt() > 0))
            {
                self.invalidate(video);
            }
            self.evicted_config[usize::from(video)] = false;
            self.header_bytes[1 + usize::from(video)] = frame.retained_bytes();
            match frame {
                MediaFrame::VideoConfig { config, .. } => self.video_config = Some(*config),
                MediaFrame::AudioConfig {
                    config,
                    audio_format,
                    ..
                } => self.audio_config = Some((*config, audio_format)),
                _ => unreachable!(),
            }
            return CacheUpdate::NewConfig;
        }
        if frame.is_metadata() && !frame.is_timed_metadata() {
            self.header_bytes[0] = frame.retained_bytes();
            self.metadata_frame = Some(frame);
            return CacheUpdate::Cached;
        }
        let first_key = frame.is_video_key_frame() && !self.seen_keyframe;
        self.seen_keyframe |= first_key;
        let bytes = frame.retained_bytes();
        let dts = frame.get_decode_timestamp_ns();
        while let Some(first) = self.gops.front().and_then(|g| g.media_frames.front()) {
            let expired = dts.saturating_sub(first.get_decode_timestamp_ns())
                >= self.max_duration_ms.saturating_mul(1_000_000);
            if !expired
                && self.total_frame_cnt < self.max_frame_cnt
                && self.bytes + bytes <= 32 * 1024 * 1024
            {
                break;
            }
            self.evict_oldest();
        }
        if bytes > 32 * 1024 * 1024 || self.max_frame_cnt == 0 {
            return CacheUpdate::Uncached;
        }
        if frame.is_video() && !frame.is_video_key_frame() && self.get_video_frame_cnt() == 0 {
            self.dropped_video_cnt += 1;
            self.non_keyframe_drops_cnt += 1;
            return CacheUpdate::Uncached;
        }
        self.video_count += usize::from(frame.is_video());
        self.timed_count += usize::from(frame.is_timed_metadata());
        if first_key
            && frame.video_layer().is_none()
            && frame.get_presentation_timestamp_ns() == dts
        {
            self.start_first_gop(Arc::new(frame));
        } else {
            if frame.is_video_key_frame() || self.gops.is_empty() {
                self.gops.push_back(Gop::default());
            }
            self.gops
                .back_mut()
                .expect("GOP created above")
                .append(Arc::new(frame));
        }
        self.bytes += bytes;
        self.total_frame_cnt += 1;
        CacheUpdate::Cached
    }

    pub(crate) fn replay(&self, count: usize) -> impl Iterator<Item = &Arc<MediaFrame>> {
        self.gops
            .iter()
            .skip(self.gops.len().saturating_sub(count))
            .flat_map(|gop| &gop.media_frames)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        audio::{AudioCodecCommon, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate},
        video::{VideoCodecCommon, VideoFrameInfo, VideoFrameUnit},
    };
    use media_core::{StreamMetadata, SubtitleFormat, TimedStreamEvent, TimedSubtitleSample};
    use tokio_util::bytes::Bytes;

    fn audio_frame(ts_ms: u64) -> MediaFrame {
        MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::AAC,
                FrameType::CodedFrames,
                SampleRate::from_hz(48_000),
                SampleFormat::F32,
                ChannelLayout::Stereo,
                ts_ms * 1_000_000,
            ),
            payload: Bytes::from_static(&[1, 2, 3, 4]),
        }
    }

    fn keyframe(ts_ms: u64) -> MediaFrame {
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_ms(ts_ms),
            ),
            payload: VideoFrameUnit::Vp8 {
                frame: Bytes::from_static(&[0x10, 0, 0, 0x9d, 0x01, 0x2a, 0x40, 0x01, 0xf0, 0x00]),
            },
        }
    }

    fn timed_event_frame(ts_ms: u64) -> MediaFrame {
        MediaFrame::Metadata {
            timestamp_nano: ts_ms * 1_000_000,
            metadata: Box::new(StreamMetadata {
                timed_event: Some(TimedStreamEvent {
                    scheme_id_uri: "urn:scte:scte35:2013:bin".to_owned(),
                    value: "1".to_owned(),
                    id: 1,
                    duration_ns: None,
                    message_data: Bytes::from_static(&[0xFC, 0x30]),
                }),
                ..Default::default()
            }),
        }
    }

    fn subtitle_frame(ts_ms: u64) -> MediaFrame {
        MediaFrame::Metadata {
            timestamp_nano: ts_ms * 1_000_000,
            metadata: Box::new(StreamMetadata {
                subtitle: Some(TimedSubtitleSample {
                    format: SubtitleFormat::WebVtt,
                    duration_ns: 2_000_000_000,
                    cue_id: Some("c1".to_owned()),
                    settings: None,
                    language: Some("en".to_owned()),
                    payload: Bytes::from_static(b"hello"),
                }),
                ..Default::default()
            }),
        }
    }

    #[test]
    fn first_keyframe_starts_at_the_matching_audio_au_without_duplicating_the_prefix() {
        let mut q = GopQueue::new(1000, 20);
        let mut bytes = 0;
        for frame in [
            audio_frame(0),
            audio_frame(20),
            audio_frame(40),
            keyframe(20),
        ] {
            bytes += frame.retained_bytes();
            assert_eq!(q.append_frame(frame), CacheUpdate::Cached);
        }
        let samples = |count| {
            q.replay(count)
                .map(|frame| (frame.is_video(), frame.get_decode_timestamp_ns()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            samples(1),
            [(true, 20_000_000), (false, 20_000_000), (false, 40_000_000)]
        );
        assert_eq!(
            samples(2),
            [
                (false, 0),
                (true, 20_000_000),
                (false, 20_000_000),
                (false, 40_000_000)
            ]
        );
        assert_eq!(q.get_gops_cnt(), 2);
        assert_eq!(q.get_audio_frame_cnt(), 3);
        assert_eq!(q.retained_bytes(), bytes);
        q.evict_oldest();
        assert_eq!(q.retained_bytes(), bytes - audio_frame(0).retained_bytes());
        assert_eq!(q.get_dropped_audio_cnt(), 1);
        q.evict_oldest();
        assert_eq!(q.retained_bytes(), 0);
        assert_eq!(q.get_dropped_audio_cnt(), 3);
        assert_eq!(q.get_dropped_video_cnt(), 1);
    }

    #[test]
    fn first_gop_never_pulls_in_a_real_audio_lead_a_different_layer_or_a_previous_gop() {
        let mut offset = keyframe(0);
        offset.set_presentation_timestamp_ns(1);
        for (audio, video) in [
            (audio_frame(0), keyframe(1)),
            (audio_frame(1), keyframe(0)),
            (audio_frame(0), offset),
            (
                audio_frame(0),
                keyframe(0).with_video_layer(Some("s".into())),
            ),
        ] {
            let mut q = GopQueue::new(1000, 20);
            q.append_frame(audio);
            q.append_frame(video);
            assert_eq!(q.replay(1).count(), 1);
            assert_eq!(q.replay(2).count(), 2);
        }
        let mut q = GopQueue::new(1000, 20);
        q.append_frame(keyframe(0));
        q.append_frame(audio_frame(20));
        q.append_frame(keyframe(20));
        assert_eq!(q.replay(1).count(), 1);
        q.invalidate(true);
        q.append_frame(keyframe(20));
        assert_eq!(q.replay(1).count(), 1);
        assert_eq!(q.replay(2).count(), 2);
    }

    #[test]
    fn first_gop_respects_eviction_and_does_not_cross_a_timed_event() {
        let mut q = GopQueue::new(1000, 1);
        q.append_frame(audio_frame(0));
        q.append_frame(keyframe(0));
        assert_eq!(q.replay(1).count(), 1);
        assert_eq!(q.get_dropped_audio_cnt(), 1);
        assert_eq!(q.retained_bytes(), keyframe(0).retained_bytes());

        let mut q = GopQueue::new(1000, 20);
        q.append_frame(audio_frame(0));
        q.append_frame(timed_event_frame(0));
        q.append_frame(keyframe(0));
        assert_eq!(q.replay(1).count(), 1);
        assert_eq!(q.replay(2).count(), 3);
        q.evict_oldest();
        q.evict_oldest();
        q.evict_oldest();
        q.append_frame(audio_frame(20));
        q.append_frame(keyframe(20));
        assert_eq!(q.replay(1).count(), 1);
    }

    #[test]
    fn gop_queue_accounts_timed_metadata_across_invalidation_and_eviction() {
        let mut q = GopQueue::new(10_000, 100);
        q.append_frame(MediaFrame::Metadata {
            timestamp_nano: 0,
            metadata: Box::new(StreamMetadata::default()),
        });
        assert!(q.metadata_frame.is_some());
        q.append_frame(audio_frame(0));
        q.append_frame(timed_event_frame(50));
        q.append_frame(subtitle_frame(100));
        assert_eq!(q.get_video_frame_cnt(), 0);
        assert_eq!(q.get_audio_frame_cnt(), 1);
        assert_eq!(q.timed_count, 2);
        assert_eq!(q.replay(1).count(), 3);

        // Audio invalidation must preserve timed metadata frames and keep counts accurate.
        q.invalidate(false);
        assert_eq!(q.get_audio_frame_cnt(), 0);
        assert_eq!(q.timed_count, 2);
        assert_eq!(q.replay(1).count(), 2);

        // Audio-only rolling eviction must decrement timed_count without bumping dropped_audio_cnt.
        q.evict_oldest();
        assert_eq!(q.timed_count, 1);
        assert_eq!(q.get_dropped_audio_cnt(), 0);
        assert_eq!(q.get_audio_frame_cnt(), 0);
    }
}
