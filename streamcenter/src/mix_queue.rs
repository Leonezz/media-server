use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use crate::errors::StreamCenterError;
use crate::gop::MediaFrame;

#[derive(Debug)]
pub struct MixQueue {
    media_frames: BTreeMap<(u64, u64), MediaFrame>, // (dts, seq)
    bytes: usize,
    video_cnt: usize,
    audio_cnt: usize,
    pure_av_max_frame_count: usize,
    capacity: usize,
    seq_counter: u64,
    arrivals: BTreeMap<u64, Instant>,
    drain_timeout: Option<Duration>,
    av_sync_tolerance: Duration,
    sync_adjustments_video: u64,
    sync_adjustments_audio: u64,
    last_video_dts_ns: Option<u64>,
    last_audio_dts_ns: Option<u64>,
}

impl MixQueue {
    pub fn new(capacity: usize, pure_av_max_frame_count: usize) -> Self {
        assert!(capacity > 0);
        assert!(pure_av_max_frame_count > 0);
        Self {
            media_frames: BTreeMap::new(),
            pure_av_max_frame_count,
            capacity,
            bytes: 0,
            video_cnt: 0,
            audio_cnt: 0,
            seq_counter: 0,
            arrivals: BTreeMap::new(),
            drain_timeout: None,
            av_sync_tolerance: Duration::from_millis(50),
            sync_adjustments_video: 0,
            sync_adjustments_audio: 0,
            last_video_dts_ns: None,
            last_audio_dts_ns: None,
        }
    }

    pub fn with_drain_timeout(mut self, timeout: Duration) -> Self {
        self.drain_timeout = Some(timeout);
        self
    }

    pub fn with_av_sync_tolerance(mut self, tolerance: Duration) -> Self {
        self.av_sync_tolerance = tolerance;
        self
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.media_frames.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.media_frames.is_empty()
    }

    #[inline]
    pub fn current_av_skew_ms(&self) -> Option<f64> {
        self.current_av_skew()
            .or_else(|| match (self.last_audio_dts_ns, self.last_video_dts_ns) {
                (Some(a), Some(v)) => Some(a as i128 - v as i128),
                _ => None,
            })
            .map(|ns| (ns as f64) / 1_000_000.0)
    }

    #[inline]
    pub fn sync_adjustments(&self) -> (u64, u64) {
        (self.sync_adjustments_video, self.sync_adjustments_audio)
    }

    fn current_av_skew(&self) -> Option<i128> {
        let first_audio = self.media_frames.iter().find(|(_, f)| f.is_audio());
        let first_video = self.media_frames.iter().find(|(_, f)| f.is_video());

        match (first_audio, first_video) {
            (Some((a_key, _)), Some((v_key, _))) => {
                let skew = a_key.0 as i128 - v_key.0 as i128;
                Some(skew)
            }
            _ => None,
        }
    }

    /// Arrival order determines latency. DTS and the sequence number determine delivery order.
    pub fn poll_timeout(&self) -> Option<Instant> {
        let (_, oldest) = self.arrivals.first_key_value()?;
        let mut delay = self.drain_timeout?;
        if self.audio_cnt == 0 || self.video_cnt == 0 {
            // Give a companion track one sync window to catch up. Release only
            // the prefix outside that window, retaining the tail for reordering.
            let (&(first, _), _) = self.media_frames.first_key_value()?;
            let (&(last, _), _) = self.media_frames.last_key_value()?;
            if Duration::from_nanos(last - first) > self.av_sync_tolerance {
                delay = delay.min(self.av_sync_tolerance);
            }
        }
        oldest.checked_add(delay)
    }

    pub fn push(&mut self, frame: MediaFrame, now: Instant) -> Result<(), StreamCenterError> {
        debug_assert!(!frame.is_sequence_header() && (frame.is_audio() || frame.is_video()));
        const MAX_BYTES: usize = 32 * 1024 * 1024;
        let bytes = frame.retained_bytes();
        if self.len() >= self.capacity || bytes > MAX_BYTES.saturating_sub(self.bytes) {
            return Err(StreamCenterError::MixQueueFull {
                codec: frame.get_codec_name(),
                frames: self.len(),
                frame_limit: self.capacity,
                bytes: self.bytes,
                incoming: bytes,
                byte_limit: MAX_BYTES,
            });
        }
        self.bytes += bytes;
        let dts = frame.get_decode_timestamp_ns();
        if frame.is_video() {
            self.video_cnt += 1;
            self.last_video_dts_ns = Some(dts);
        } else {
            self.audio_cnt += 1;
            self.last_audio_dts_ns = Some(dts);
        }
        self.media_frames.insert((dts, self.seq_counter), frame);
        self.arrivals.insert(self.seq_counter, now);
        self.seq_counter = self.seq_counter.wrapping_add(1);
        Ok(())
    }

    fn pop_first(&mut self) -> Option<MediaFrame> {
        let ((_, seq), frame) = self.media_frames.pop_first()?;
        self.arrivals.remove(&seq);
        self.bytes -= frame.retained_bytes();
        if frame.is_video() {
            self.video_cnt -= 1;
        } else {
            self.audio_cnt -= 1;
        }
        Some(frame)
    }

    /// A skewed pair is released in DTS order. Count early releases separately from drops.
    /// Discarding a keyframe here would leave all following interframes undecodable.
    pub fn drain_ready(&mut self, now: Instant) -> Vec<MediaFrame> {
        let mut ready = Vec::new();
        while !self.is_empty() {
            if self.video_cnt == 0 || self.audio_cnt == 0 {
                if self.len() < self.pure_av_max_frame_count
                    && self.poll_timeout().is_none_or(|deadline| now < deadline)
                {
                    break;
                }
            } else if let Some(skew) = self.current_av_skew()
                && skew.unsigned_abs() > self.av_sync_tolerance.as_nanos()
            {
                if skew > 0 {
                    self.sync_adjustments_video += 1;
                } else {
                    self.sync_adjustments_audio += 1;
                }
            }
            ready.push(self.pop_first().expect("non-empty queue"));
        }
        ready
    }

    /// Drain the shortest DTS prefix containing all frames of the old configuration.
    /// Later frames of unrelated tracks keep their original deadlines.
    pub(crate) fn flush_before_config(&mut self, config: &MediaFrame) -> Vec<MediaFrame> {
        let Some((&end, _)) = self.media_frames.iter().rev().find(|(_, frame)| {
            frame.is_audio() == config.is_audio() && frame.video_layer() == config.video_layer()
        }) else {
            return Vec::new();
        };
        let mut frames = Vec::new();
        while self
            .media_frames
            .first_key_value()
            .is_some_and(|(key, _)| *key <= end)
        {
            frames.push(self.pop_first().expect("non-empty queue"));
        }
        frames
    }

    /// Complete all accepted input before EOS.
    pub fn flush(&mut self) -> Vec<MediaFrame> {
        let mut frames = Vec::with_capacity(self.len());
        while let Some(frame) = self.pop_first() {
            frames.push(frame);
        }
        frames
    }
}
