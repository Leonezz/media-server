//! Bounded DTS merge for one ordered video track and one ordered audio track.
//! Retain the original arrival time, timestamps and per-track configuration order.
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use super::QueueLimits;
use crate::MediaFrame;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Lane {
    Video,
    Audio,
}

impl Lane {
    fn other(self) -> Self {
        match self {
            Self::Audio => Self::Video,
            Self::Video => Self::Audio,
        }
    }
}

fn precedes(lane: Lane, dts: u64, other_dts: u64) -> bool {
    dts < other_dts || (dts == other_dts && lane == Lane::Video)
}

struct Pending<M> {
    lane: Lane,
    received_at: Instant,
    frame: MediaFrame,
    source: M,
    bytes: usize,
}

/// One sample that did not fit in the interleave window. A live source
/// can stop waiting for a silent peer. A reader with an unfinished peer
/// sample must report the limit instead of crossing that sample's DTS.
pub struct Blocked<'a, M> {
    queue: &'a mut AvInterleave<M>,
    item: Pending<M>,
}

impl<M> Blocked<'_, M> {
    pub fn pause_peer(self, emit: &mut impl FnMut(Instant, MediaFrame, M)) {
        let Self { queue, item } = self;
        queue.pause(item.lane.other(), emit);
        queue.accept(item.lane, &item.frame);
        emit(item.received_at, item.frame, item.source);
    }
}

/// Holds two tracks on one decode clock while one waits for assembly.
/// A single FIFO suffices: at most one track can be ahead of the other.
/// `M` holds any resolved packet provenance needed when a frame is released.
pub struct AvInterleave<M> {
    waiting: [bool; 2],
    through: [Option<u64>; 2],
    pending: VecDeque<Pending<M>>,
    bytes: usize,
    limits: QueueLimits,
}

impl<M> Default for AvInterleave<M> {
    fn default() -> Self {
        Self {
            waiting: [true; 2],
            // No sample can precede DTS zero. Lead ties with video so a
            // downstream keyframe gate cannot consume the first audio AU.
            through: [None, Some(0)],
            pending: VecDeque::new(),
            bytes: 0,
            // Allow a 15-picture reordering window at 24 fps and a
            // gap watchdog. A stopped peer cannot stall the session forever.
            limits: QueueLimits::new(128, 32 * 1024 * 1024, Duration::from_secs(1))
                .expect("valid interleave limits"),
        }
    }
}

impl<M> AvInterleave<M> {
    /// Resume waiting even before the replacement's first sample is ready.
    pub fn resume(&mut self, lane: Lane) {
        self.waiting[lane as usize] = true;
    }

    fn accept(&mut self, lane: Lane, frame: &MediaFrame) {
        if !frame.is_sequence_header() && !frame.is_metadata() {
            let progress = &mut self.through[lane as usize];
            *progress = Some(progress.unwrap_or(0).max(frame.get_decode_timestamp_ns()));
            self.resume(lane);
        }
    }

    /// Preserve provenance and charge any separately allocated bytes to the queue.
    #[must_use = "handle a full interleave window before accepting another sample"]
    pub fn offer(
        &mut self,
        now: Instant,
        lane: Lane,
        frame: MediaFrame,
        source: M,
        heap: usize,
        emit: &mut impl FnMut(Instant, MediaFrame, M),
    ) -> Option<Blocked<'_, M>> {
        // Configurations and metadata are FIFO barriers within their own
        // track. Neither announces progress of the decode clock.
        let sample = !frame.is_sequence_header() && !frame.is_metadata();
        let dts = frame.get_decode_timestamp_ns();
        let peer = lane.other();
        if sample {
            self.release_peer(peer, |t| precedes(peer, t, dts), emit);
        }
        if self.pending.front().map_or(
            !sample
                || self.through[peer as usize].is_some_and(|through| dts <= through)
                || !self.waiting[peer as usize],
            |head| head.lane == peer,
        ) {
            self.accept(lane, &frame);
            emit(now, frame, source);
            if sample && lane == Lane::Video {
                self.release_peer(peer, |t| t == dts, emit);
            }
            return None;
        }
        let bytes = frame
            .retained_bytes()
            .saturating_add(size_of::<Pending<M>>() - size_of::<MediaFrame>())
            .saturating_add(heap);
        let item = Pending {
            lane,
            received_at: now,
            frame,
            source,
            bytes,
        };
        if self.pending.len() >= self.limits.max_frames()
            || bytes > self.limits.max_bytes() - self.bytes
        {
            return Some(Blocked { queue: self, item });
        }
        self.accept(lane, &item.frame);
        self.bytes += bytes;
        self.pending.push_back(item);
        None
    }

    fn release_peer(
        &mut self,
        peer: Lane,
        due: impl Fn(u64) -> bool,
        emit: &mut impl FnMut(Instant, MediaFrame, M),
    ) {
        while let Some(head) = self.pending.front()
            && head.lane == peer
            && (head.frame.is_sequence_header()
                || head.frame.is_metadata()
                || due(head.frame.get_decode_timestamp_ns()))
        {
            self.release(emit);
        }
    }

    fn release(&mut self, emit: &mut impl FnMut(Instant, MediaFrame, M)) {
        let item = self.pending.pop_front().expect("pending interleaved frame");
        self.bytes -= item.bytes;
        emit(item.received_at, item.frame, item.source);
    }

    /// Stop waiting for a quiet or ended track. Its own queued samples still
    /// respect the other track's clock until that track pauses, expires or ends.
    pub fn pause(&mut self, lane: Lane, emit: &mut impl FnMut(Instant, MediaFrame, M)) {
        self.waiting[lane as usize] = false;
        if self.pending.front().is_some_and(|head| head.lane != lane) {
            self.finish(emit);
        }
    }

    /// A partially received sample is not a silent peer. Never wake just
    /// to flush a sample that would overtake it. The caller supplies the
    /// current assembly head again after each read, without rearming a timer.
    pub fn poll_timeout(&self, assembling: Option<(Lane, u64)>) -> Option<Instant> {
        let head = self.pending.front()?;
        if let Some((peer, dts)) = assembling
            && head.lane != peer
            && !precedes(head.lane, head.frame.get_decode_timestamp_ns(), dts)
        {
            return None;
        }
        head.received_at.checked_add(self.limits.max_age())
    }

    pub fn expire(
        &mut self,
        now: Instant,
        assembling: Option<(Lane, u64)>,
        mut emit: impl FnMut(Instant, MediaFrame, M),
    ) {
        if let Some(head) = self.pending.front()
            && now.saturating_duration_since(head.received_at) >= self.limits.max_age()
        {
            let lane = head.lane;
            if let Some((peer, dts)) = assembling
                && peer != lane
            {
                self.release_peer(lane, |t| precedes(lane, t, dts), &mut emit);
            } else {
                self.pause(lane.other(), &mut emit);
            }
        }
    }

    /// Release the committed prefix when this pairing ends, never at a read boundary.
    pub fn finish(&mut self, mut emit: impl FnMut(Instant, MediaFrame, M)) {
        while !self.pending.is_empty() {
            self.release(&mut emit);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use codec_common::{
        FrameType,
        audio::{AudioCodecCommon, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate},
    };

    fn audio(dts: u64) -> MediaFrame {
        MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                dts,
            ),
            payload: Bytes::from_static(&[0xf8, 0xff, 0xfe]),
        }
    }

    #[test]
    fn a_known_peer_limits_expiry_without_rearming_the_oldest_wait() {
        let mut queue = AvInterleave::default();
        let now = Instant::now();
        let mut sent = Vec::new();
        let mut emit = |_, _: MediaFrame, tag| sent.push(tag);
        for t in 1..=3 {
            assert!(
                queue
                    .offer(now, Lane::Audio, audio(t), t, 0, &mut emit)
                    .is_none()
            );
        }
        let video = Some((Lane::Video, 2));
        let deadline = queue.poll_timeout(video).unwrap();
        queue.expire(deadline, video, &mut emit);
        assert!(queue.poll_timeout(video).is_none());
        assert_eq!(queue.poll_timeout(None), Some(deadline));
        assert_eq!(queue.pending.front().unwrap().source, 2);
        queue.expire(deadline, None, &mut emit);
        assert_eq!(sent, [1, 2, 3]);
    }

    #[test]
    fn exact_byte_and_frame_limits_charge_provenance_and_release_once() {
        let now = Instant::now();
        let extra = 64;
        let cost =
            audio(1).retained_bytes() + size_of::<Pending<u64>>() - size_of::<MediaFrame>() + extra;
        for (frames, bytes) in [(2, usize::MAX), (8, cost * 2)] {
            let mut q = AvInterleave {
                limits: QueueLimits::new(frames, bytes, Duration::from_secs(1)).unwrap(),
                ..Default::default()
            };
            let mut delivered = Vec::new();
            let mut emit =
                |_, frame: MediaFrame, tag| delivered.push((frame.get_decode_timestamp_ns(), tag));
            for i in 1..=2 {
                assert!(
                    q.offer(now, Lane::Audio, audio(i), i + 10, extra, &mut emit)
                        .is_none()
                );
            }
            assert_eq!(q.bytes, 2 * cost);
            assert_eq!(q.pending.len(), 2);
            let blocked = q
                .offer(now, Lane::Audio, audio(3), 13, extra, &mut emit)
                .unwrap();
            assert!(blocked.queue.waiting[Lane::Video as usize]);
            assert_eq!(blocked.queue.through[Lane::Audio as usize], Some(2));
            assert_eq!(blocked.queue.pending.len(), 2);
            assert_eq!(blocked.queue.bytes, cost * 2);
            blocked.pause_peer(&mut emit);
            assert_eq!(q.through[Lane::Audio as usize], Some(3));
            assert!(!q.waiting[Lane::Video as usize]);
            assert!(
                q.offer(now, Lane::Audio, audio(4), 14, extra, &mut emit)
                    .is_none()
            );
            assert!(q.poll_timeout(None).is_none());
            assert_eq!(q.bytes, 0);
            q.finish(emit);
            assert_eq!(delivered, [(1, 11), (2, 12), (3, 13), (4, 14)]);
        }
    }
}
