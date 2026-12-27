//! WHEP uses the shared delivery queue. The session remains responsible for PLI
//! and protocol shutdown while the sink's in-flight write stays pinned.
use std::sync::{Arc, Mutex};

use super::session::{Media, MediaAction};
use crate::{engine::WebRtcClientEvent, errors::WebRtcClientResult};
use client_utils::{
    errors::ClientUtilsResult,
    sink::{DeliveryDriver, DeliveryProgress, FrameSink, SessionOptions},
    tap::WireTap,
};

pub(super) fn new<'a, S: FrameSink, T: WireTap>(
    sink: &'a mut S,
    session: &SessionOptions,
    video: bool,
    tap: &Arc<Mutex<T>>,
) -> WebRtcClientResult<impl Media + 'a> {
    Ok(DeliveryDriver::new_with_tap(
        sink,
        session.delivery,
        video,
        tap,
    )?)
}

impl<S: FrameSink, T: WireTap> Media for DeliveryDriver<S, T> {
    fn on_media_established(&mut self, session: &webrtc_proto::negotiate::ClientNegotiatedSession) {
        self.set_video_track(session.video.is_some());
    }

    fn on_event(&mut self, event: WebRtcClientEvent) -> WebRtcClientResult<()> {
        if let WebRtcClientEvent::MediaFrame(frame) = event {
            self.offer(*frame)?;
        }
        Ok(())
    }
    async fn drive_media(&mut self) -> WebRtcClientResult<MediaAction> {
        Ok(match self.progress().await? {
            DeliveryProgress::Advanced => MediaAction::Continue,
            DeliveryProgress::ConsumerClosed => MediaAction::End,
            DeliveryProgress::RequestKeyframe => MediaAction::RequestKeyFrame,
        })
    }
    async fn finish(&mut self) -> ClientUtilsResult<()> {
        self.drain(false).await
    }
    fn settle_delivery(&mut self) -> ClientUtilsResult<()> {
        self.flush_ready()
    }
    fn frames_delivered(&self) -> u64 {
        self.delivered()
    }
}

#[tokio::test(start_paused = true)]
async fn live_header_replay_keeps_frame_identity_and_starts_a_new_submission() {
    use std::time::{Duration, Instant};

    use client_utils::{
        sink::{SequencedMediaFrame, frame_channel},
        tap::{MemoryTap, TapDeliveryStep::*, TapEvent, TapQosEvent},
    };
    use codec_common::{
        FrameType,
        audio::{AudioCodecCommon, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate},
    };
    use media_core::{
        MediaFrame,
        delivery::{DeliveryPolicy, QueueLimits},
    };

    let session = SessionOptions {
        delivery: DeliveryPolicy::Live {
            limits: QueueLimits::new(2, 4096, Duration::from_secs(3)).unwrap(),
            recovery_timeout: Duration::from_secs(3),
        },
        ..SessionOptions::default()
    };
    let shared = Arc::new(Mutex::new(MemoryTap::new()));
    let (mut sink, mut received) = frame_channel(8);
    let mut playback = new(&mut sink, &session, false, &shared).unwrap();
    let event = |frame_seq, frame| {
        WebRtcClientEvent::MediaFrame(Box::new(SequencedMediaFrame {
            frame_seq,
            received_at: Instant::now(),
            frame,
        }))
    };
    playback
        .on_event(event(
            41,
            MediaFrame::Metadata {
                timestamp_nano: 0,
                metadata: Default::default(),
            },
        ))
        .unwrap();
    playback.finish().await.unwrap();

    // Exceed the two-frame budget with media only. Recovery prepends the
    // retained metadata to the last audio frame without a second offer.
    for seq in 42..=44 {
        playback
            .on_event(event(
                seq,
                MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        AudioCodecCommon::OPUS,
                        FrameType::CodedFrames,
                        SampleRate::Hz48000,
                        SampleFormat::S16,
                        ChannelLayout::Stereo,
                        seq,
                    ),
                    payload: tokio_util::bytes::Bytes::from_static(b"audio"),
                },
            ))
            .unwrap();
    }
    playback.finish().await.unwrap();
    assert_eq!(playback.frames_delivered(), 3);
    for expected in [41, 41, 44] {
        assert_eq!(received.try_recv().unwrap().frame_seq, expected);
    }
    let receipts: Vec<_> = shared
        .lock()
        .unwrap()
        .snapshot()
        .into_iter()
        .filter_map(|(_, event)| match event {
            TapEvent::Qos(TapQosEvent::FrameDelivery {
                frame_seq: 41,
                submission,
                step,
            }) => Some((step, submission)),
            _ => None,
        })
        .collect();
    assert_eq!(
        receipts,
        [
            (Offered, None),
            (Submitted, Some(1)),
            (Flushed, Some(1)),
            (Submitted, Some(2)),
            (Flushed, Some(2)),
        ]
    );
}
