//! Ordered WHEP delivery. A pending write lives in the sink, independently
//! of the short-lived futures polled by the session's socket and timer loop.
use std::{
    collections::VecDeque,
    future::{pending, poll_fn},
    pin::Pin,
};

use client_utils::sink::{MediaSink, SequencedMediaFrame};
use futures::{Sink, sink};
use media_core::MediaFrame;

use super::session::{Media, MediaAction};
use crate::engine::WebRtcClientEvent;

const MAX_PENDING_FRAMES: usize = 64;

struct Playback<D> {
    output: Pin<Box<D>>,
    backlog: Backlog,
}

pub(super) fn new<S: MediaSink>(sink: &mut S) -> impl Media + '_ {
    Playback {
        output: Box::pin(sink::unfold(sink, |sink, frame| async move {
            sink.send_frame(frame).await.map(|()| sink)
        })),
        backlog: Backlog::default(),
    }
}

impl<D: Sink<SequencedMediaFrame> + Send> Media for Playback<D> {
    fn on_event(&mut self, event: WebRtcClientEvent) -> MediaAction {
        match event {
            WebRtcClientEvent::MediaFrame(frame) => self.backlog.push(frame),
            _ => MediaAction::Continue,
        }
    }

    async fn drive_media(&mut self) -> Option<MediaFrame> {
        loop {
            // Unfold's poll_ready completes the previous send before accepting
            // another item. Never pop an item while the sink is still busy.
            if poll_fn(|cx| self.output.as_mut().poll_ready(cx))
                .await
                .is_err()
            {
                return None;
            }
            let Some(frame) = self.backlog.frames.pop_front() else {
                return pending().await;
            };
            if self.output.as_mut().start_send(*frame).is_err() {
                return None;
            }
        }
    }
}

#[derive(Default)]
struct Backlog {
    frames: VecDeque<Box<SequencedMediaFrame>>,
    waiting_for_keyframe: bool,
}

impl Backlog {
    fn push(&mut self, frame: Box<SequencedMediaFrame>) -> MediaAction {
        let mut action = MediaAction::Continue;
        if self.frames.len() == MAX_PENDING_FRAMES {
            // Drop stale media as a batch. Keep the latest decoder state in
            // its original order and never resume video on a dependent frame.
            let mut headers = [const { None }; 3];
            for item in self.frames.drain(..) {
                match item.frame {
                    MediaFrame::Metadata { .. } => headers[0] = Some(item),
                    MediaFrame::VideoConfig { .. } => headers[1] = Some(item),
                    MediaFrame::AudioConfig { .. } => headers[2] = Some(item),
                    MediaFrame::Video { .. } => self.waiting_for_keyframe = true,
                    MediaFrame::Audio { .. } => {}
                }
            }
            self.frames.extend(headers.into_iter().flatten());
            self.frames
                .make_contiguous()
                .sort_by_key(|item| item.frame_seq);
            if self.waiting_for_keyframe && !frame.frame.is_video_key_frame() {
                action = MediaAction::RequestKeyFrame;
            }
        }
        if frame.frame.is_video_key_frame() {
            self.waiting_for_keyframe = false;
        } else if self.waiting_for_keyframe && matches!(frame.frame, MediaFrame::Video { .. }) {
            return action;
        }
        self.frames.push_back(frame);
        action
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use codec_common::{
        FrameType, MediaFrameTimestamp,
        audio::{AudioCodecCommon, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate},
        video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
    };
    use tokio_util::bytes::Bytes;

    use super::*;

    fn item(frame_seq: u64, frame: MediaFrame) -> Box<SequencedMediaFrame> {
        Box::new(SequencedMediaFrame {
            frame_seq,
            received_at: Instant::now(),
            frame,
        })
    }

    fn video(kind: FrameType) -> MediaFrame {
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                kind,
                MediaFrameTimestamp::with_timestamp_ms(0),
            ),
            payload: VideoFrameUnit::Vp8 {
                frame: Bytes::new(),
            },
        }
    }

    fn audio() -> MediaFrame {
        MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                0,
            ),
            payload: Bytes::new(),
        }
    }

    #[test]
    fn lag_keeps_latest_config_and_resumes_video_at_a_keyframe() {
        let mut backlog = Backlog::default();
        let config = MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::Vp8(Default::default())),
            layer_id: None,
        };
        for seq in 0..MAX_PENDING_FRAMES as u64 {
            let frame = match seq {
                0 | 5 => config.clone(),
                1 => video(FrameType::KeyFrame),
                _ => video(FrameType::CodedFrames),
            };
            assert!(matches!(
                backlog.push(item(seq, frame)),
                MediaAction::Continue
            ));
        }
        assert!(matches!(
            backlog.push(item(70, video(FrameType::CodedFrames))),
            MediaAction::RequestKeyFrame
        ));
        backlog.push(item(71, audio()));
        backlog.push(item(72, video(FrameType::CodedFrames)));
        backlog.push(item(73, video(FrameType::KeyFrame)));
        backlog.push(item(74, video(FrameType::CodedFrames)));
        let seq: Vec<_> = backlog.frames.iter().map(|f| f.frame_seq).collect();
        assert_eq!(seq, [5, 71, 73, 74]);
    }

    #[test]
    fn lag_on_an_audio_only_track_never_requests_video() {
        let mut backlog = Backlog::default();
        for seq in 0..(MAX_PENDING_FRAMES * 3) as u64 {
            assert!(matches!(
                backlog.push(item(seq, audio())),
                MediaAction::Continue
            ));
            assert!(backlog.frames.len() <= MAX_PENDING_FRAMES);
            assert_eq!(backlog.frames.back().unwrap().frame_seq, seq);
        }
    }
}
