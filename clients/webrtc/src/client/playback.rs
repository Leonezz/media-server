//! WHEP uses the shared delivery queue. The session remains responsible for PLI
//! and protocol shutdown while the sink's in-flight write stays pinned.
use std::sync::{Arc, Mutex};

use super::session::{Media, MediaAction};
use crate::{engine::WebRtcClientEvent, errors::WebRtcClientResult};
use client_utils::{
    errors::ClientUtilsResult,
    sink::{
        DeliveryDriver, DeliveryProgress, FrameSink, PlaybackTracks, SequencedMediaFrame,
        SessionOptions,
    },
    tap::WireTap,
};

pub(super) fn new<'a, S: FrameSink, T: WireTap>(
    sink: &'a mut S,
    session: &SessionOptions,
    video: bool,
    tap: &Arc<Mutex<T>>,
) -> WebRtcClientResult<DeliveryDriver<&'a mut S, T>> {
    Ok(DeliveryDriver::new_with_tap(
        sink,
        session.delivery,
        video,
        tap,
    )?)
}

impl<S: FrameSink, T: WireTap> Media for DeliveryDriver<S, T> {
    fn on_media_established(&mut self, session: &webrtc_proto::negotiate::ClientNegotiatedSession) {
        self.set_playback_tracks(Some(PlaybackTracks {
            audio: session.audio.is_some(),
            video: session.video.is_some(),
        }));
    }

    fn on_event(&mut self, event: WebRtcClientEvent) -> WebRtcClientResult<()> {
        match event {
            WebRtcClientEvent::MediaFrame(frame) => self.offer(*frame)?,
            WebRtcClientEvent::RtpDiscontinuity { video: true, .. } => {
                self.require_video_keyframe()
            }
            _ => {}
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
    async fn finish(
        &mut self,
        prefix: std::collections::VecDeque<SequencedMediaFrame>,
    ) -> ClientUtilsResult<()> {
        self.drain_with_prefix(false, prefix).await
    }
    fn settle_delivery(&mut self) -> ClientUtilsResult<()> {
        self.flush_ready()
    }
    fn frames_delivered(&self) -> u64 {
        self.delivered()
    }
    fn last_video_delivered(&self) -> Option<u64> {
        self.delivered_video_seq()
    }
}

#[test]
fn ordered_whep_reports_only_the_audio_and_video_accepted_in_the_answer() {
    use webrtc_proto::{
        cert::WebRtcCertificate,
        negotiate::{
            NegotiateParams, SessionRole, WhepClientOfferParams, WhepMsidConfig,
            apply_client_offer_answer, build_whep_client_offer, negotiate_sdp,
        },
        types::IceMode,
    };

    let client = WebRtcCertificate::generate().unwrap();
    let server = WebRtcCertificate::generate().unwrap();
    for (has_audio, has_video) in [(true, false), (false, true), (true, true)] {
        let mut session = build_whep_client_offer(WhepClientOfferParams {
            local_ufrag: "cliWhepU",
            local_pwd: "cliWhepPassword1234567890",
            cert_fingerprint: &client.sha256_fingerprint,
            local_candidates: &[],
            want_video: true,
            want_audio: true,
            preferred_video_codec: None,
            enable_trickle: true,
        })
        .unwrap();
        let answer = negotiate_sdp(NegotiateParams {
            role: SessionRole::WhepPlay,
            offer_sdp: &session.local_sdp,
            local_ufrag: "srvWhepU",
            local_pwd: "srvWhepPassword1234567890",
            cert_fingerprint: &server.sha256_fingerprint,
            candidate_ips: &["127.0.0.1".parse().unwrap()],
            udp_port: 8000,
            tcp_port: None,
            ice_mode: IceMode::Lite,
            has_video,
            has_audio,
            whep_msid: WhepMsidConfig::default(),
        })
        .unwrap();
        apply_client_offer_answer(&mut session, &answer.answer_sdp).unwrap();
        assert!(session.offered.video && session.offered.audio);
        let (mut sink, _frames) = client_utils::sink::frame_channel(1);
        let (tx, selected) = tokio::sync::watch::channel(None);
        let mut media = new(
            &mut sink,
            &SessionOptions::ordered(),
            true,
            &Arc::new(Mutex::new(client_utils::tap::NoopTap)),
        )
        .unwrap()
        .with_track_selection(Some(tx));
        assert!(!selected.has_changed().unwrap());
        media.on_media_established(&session);
        assert!(selected.has_changed().unwrap());
        assert_eq!(
            *selected.borrow(),
            Some(PlaybackTracks {
                audio: has_audio,
                video: has_video
            })
        );
        assert_eq!(media.delivered(), 0);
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
    playback.finish(Default::default()).await.unwrap();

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
    playback.finish(Default::default()).await.unwrap();
    assert_eq!(playback.frames_delivered(), 3);
    for expected in [41, 41, 44] {
        assert_eq!(received.try_recv().unwrap().frame_seq, expected);
    }
    use media_core::delivery::{
        LiveQueueDecision, QueueEffect, QueueFrameAction, QueueTrigger, RecoveryCause,
    };
    let observed = shared.lock().unwrap().snapshot();
    let decisions: Vec<_> = observed
        .iter()
        .filter_map(|(_, event)| match event {
            TapEvent::Qos(TapQosEvent::LiveQueue(decision)) => Some(*decision),
            _ => None,
        })
        .collect();
    let selected = |frame, action| LiveQueueDecision {
        trigger: QueueTrigger::Offer { frame_seq: 44 },
        effect: QueueEffect::Frame { frame, action },
    };
    let cause = RecoveryCause::FrameLimit;
    assert_eq!(
        decisions,
        [
            selected(42, QueueFrameAction::Trimmed { cause }),
            selected(43, QueueFrameAction::Trimmed { cause }),
            selected(41, QueueFrameAction::HeaderScheduled),
            selected(44, QueueFrameAction::RecoveryPoint { cause }),
        ]
    );
    let receipts: Vec<_> = observed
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
