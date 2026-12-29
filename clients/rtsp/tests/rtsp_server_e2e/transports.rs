use std::time::Duration;

use client_utils::{
    sink::frame_channel,
    tap::{
        MemoryTap, RtpWireTransport, TapDeliveryStep, TapDir, TapEvent, TapHandshakeEvent,
        TapQosEvent, TapSignalingEvent, TapTransportKind,
    },
};
use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use futures::StreamExt;
use rtsp_client::{
    client::{RtspClient, RtspClientConfig},
    engine::{RtspClientEngineConfig, RtspNegotiatedTransport, RtspTransportPreference},
    errors::RtspClientError,
};
use rtsp_formats::consts::status::RtspStatus;

use super::{
    TestRtspEnv, both_tracks, finish,
    fixtures::{build_codec_opus_sequence, build_h264_aac_fua_sequence},
    send_frames, start_player, start_publisher, subscribed, wait_for_video_and_opus,
};

#[tokio::test]
async fn missing_stream_returns_not_found_on_describe() {
    let env = TestRtspEnv::start().await;
    let missing_url = format!("rtsp://{}/live/missing_stream", env.addr);
    let (mut sink, _rx) = frame_channel(4);
    let err = RtspClient::default()
        .pull_into_sink(&missing_url, &mut sink)
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        RtspClientError::UnexpectedStatus {
            method: "DESCRIBE",
            status: RtspStatus::NotFound,
            ..
        }
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_rtsp_tcp_interleaved_fua_lineage_e2e() {
    let env = TestRtspEnv::start().await;
    let url = format!("rtsp://{}/live/tcp_avc_aac_fua", env.addr);
    let pub_tap = MemoryTap::new();
    let play_tap = MemoryTap::new();

    let (pub_tx, pub_handle) =
        start_publisher(&url, RtspClient::default().with_tap(pub_tap.clone()), None);
    let mut seq = build_h264_aac_fua_sequence();
    let trailing = seq.split_off(7);
    send_frames(&pub_tx, seq).await;
    env.wait_for("tcp_avc_aac_fua", both_tracks).await;
    let (mut play_rx, play_handle) =
        start_player(&url, RtspClient::default().with_tap(play_tap.clone()), None);
    env.wait_for("tcp_avc_aac_fua", subscribed).await;
    send_frames(&pub_tx, trailing).await;
    let mut received = Vec::new();
    tokio::time::timeout(Duration::from_secs(4), async {
        while received.len() < 5 {
            received.push(play_rx.next().await.expect("early end of TCP playback"));
        }
    })
    .await
    .expect("timed out waiting for TCP playback");
    // Closing the publisher sends BYE and TEARDOWN and closes the subscriber.
    drop(pub_tx);

    let pub_report = finish(pub_handle).await;
    let play_report = finish(play_handle).await;
    for report in [&pub_report, &play_report] {
        assert_eq!(report.tracks.len(), 2);
        assert!(
            report
                .tracks
                .iter()
                .all(|t| matches!(t.transport, RtspNegotiatedTransport::TcpInterleaved { .. }))
        );
    }
    assert!(pub_report.frames_published >= 5);
    assert!(play_report.frames_received >= 5);

    while let Some(item) = play_rx.next().await {
        received.push(item);
    }
    assert_eq!(received.len() as u64, play_report.frames_received);
    let video = received
        .iter()
        .find(|item| {
            item.frame.video_codec_id() == Some(VideoCodecCommon::AVC)
                && item.frame.is_video_key_frame()
                && item.frame.payload_bytes_len() >= 9_000
        })
        .expect("received fragmented AVC keyframe");
    let events = play_tap.snapshot();
    use media_core::delivery::{LiveQueueDecision, QueueEffect, QueueFrameAction, QueueTrigger};
    let lineage = events
        .iter()
        .position(|(_, event)| {
            matches!(event,
                TapEvent::Qos(TapQosEvent::FrameLineage {frame_seq, units, ..})
                    if *frame_seq == video.frame_seq && units.len() >= 6
            )
        })
        .expect("lineage of the received keyframe");
    assert!(events[..lineage].iter().any(|(_, event)| matches!(
        event,
        TapEvent::Qos(TapQosEvent::LiveQueue(LiveQueueDecision {
            trigger: QueueTrigger::VideoSelected,
            effect: QueueEffect::WaitingForKeyframe,
        }))
    )));
    let resumed = events[lineage + 1..].iter().filter(|(_, event)| {
        matches!(event,
            TapEvent::Qos(TapQosEvent::LiveQueue(LiveQueueDecision {
                trigger: QueueTrigger::Offer { frame_seq },
                effect: QueueEffect::Frame { frame, action: QueueFrameAction::KeyframeResumed },
            })) if *frame_seq == video.frame_seq && frame == frame_seq
        )
    });
    assert_eq!(resumed.count(), 1);
    let receipts: Vec<_> = events[lineage + 1..]
        .iter()
        .filter_map(|(_, event)| match event {
            TapEvent::Qos(TapQosEvent::FrameDelivery {
                frame_seq,
                submission,
                step,
            }) if *frame_seq == video.frame_seq => Some((*step, *submission)),
            _ => None,
        })
        .collect();
    assert!(matches!(
        receipts.as_slice(),
        [
            (TapDeliveryStep::Offered, None),
            (TapDeliveryStep::Submitted, Some(id)),
            (TapDeliveryStep::Flushed, Some(done))
        ] if *id > 0 && id == done
    ));
    assert!(
        received
            .iter()
            .any(|item| { item.frame.audio_codec_id() == Some(AudioCodecCommon::AAC) })
    );

    assert_interleaved_tap("publisher", "announce", &pub_tap);
    assert_interleaved_tap("player", "describe", &play_tap);
}

fn assert_interleaved_tap(label: &str, expected_sdp_kind: &str, tap: &MemoryTap) {
    let events = tap.snapshot();
    assert!(
        events.iter().any(|(_, ev)| matches!(
            ev,
            TapEvent::Handshake(TapHandshakeEvent::TcpConnected { .. })
        )),
        "{label} missing TcpConnected"
    );
    for expected in [TapDir::Tx, TapDir::Rx] {
        assert!(
            events.iter().any(|(_, ev)| matches!(
                ev,
                TapEvent::Signaling(TapSignalingEvent::RtspControl {direction, ..}) if *direction == expected
            )),
            "{label} missing {expected:?} RtspControl"
        );
    }
    assert!(
        events.iter().any(|(_, ev)| matches!(
            ev,
            TapEvent::Signaling(TapSignalingEvent::Sdp { kind, .. }) if *kind == expected_sdp_kind
        )),
        "{label} missing SDP({expected_sdp_kind})"
    );
    assert!(
        events.iter().any(|(_, ev)| matches!(
            ev,
            TapEvent::TransportUnit {
                kind: TapTransportKind::Rtp {
                    transport: RtpWireTransport::TcpInterleaved { .. },
                    ..
                },
                ..
            }
        )),
        "{label} missing TcpInterleaved RTP tap"
    );
    assert!(
        events.iter().any(|(_, ev)| matches!(
            ev,
            TapEvent::Qos(TapQosEvent::FrameLineage {
                units,
                missing_fragments: 0,
                is_keyframe: true,
                ..
            }) if units.len() >= 6
        )),
        "{label} missing >=6-RTP-packet FU-A keyframe FrameLineage"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rtsp_replay_keeps_source_av_phase_on_interleaved_and_udp() {
    use client_utils::sink::ClientControl;
    use stream_center::{
        events::{PublishRequest, SubscribeRequest},
        gop::MediaFrame,
        stream_source::{PlayProtocol, PublishProtocol},
    };
    use stream_types::StreamIdentifier;
    use tokio::sync::mpsc;

    const PHASE_NS: u64 = 13_500_000;
    let env = TestRtspEnv::start().await;
    let id = StreamIdentifier::new("live".into(), "rtsp-phase".into()).unwrap();
    let publisher = env
        .sc_tx
        .publish(PublishRequest::new(PublishProtocol::RTMP, id.clone()))
        .await
        .unwrap();
    let mut witness = env
        .sc_tx
        .subscribe(SubscribeRequest::current(
            PlayProtocol::RTMP,
            id,
            Default::default(),
        ))
        .await
        .unwrap();
    let mut frames = build_codec_opus_sequence(VideoCodecCommon::VP8);
    frames.truncate(4);
    let audio = frames.last_mut().unwrap();
    assert!(matches!(audio, MediaFrame::Audio { .. }));
    audio.set_presentation_timestamp_ns(PHASE_NS);
    audio.set_decode_timestamp_ns(PHASE_NS);
    for frame in frames {
        publisher.send(frame).await.unwrap();
    }
    // Wait for the whole, single cached GOP. There will be no more live
    // packets to mask a lost prefix or manufacture timing from arrival.
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            if let MediaFrame::Audio { .. } = witness.recv().await.unwrap().unwrap() {
                break;
            }
        }
    })
    .await
    .expect("source GOP was not committed");
    witness.close().await.unwrap();

    for transport in [
        RtspTransportPreference::TcpInterleaved,
        RtspTransportPreference::UdpUnicast,
    ] {
        let (stop, controls) = mpsc::channel(1);
        let (mut rx, task) = start_player(
            &format!("rtsp://{}/live/rtsp-phase", env.addr),
            RtspClient::new(RtspClientConfig {
                engine: RtspClientEngineConfig {
                    transport,
                    ..Default::default()
                },
                ..Default::default()
            }),
            Some(controls),
        );
        let (mut video, mut audio) = (None, None);
        tokio::time::timeout(Duration::from_secs(4), async {
            while video.is_none() || audio.is_none() {
                let item = rx.next().await.expect("truncated RTSP replay");
                let time = item.frame.get_presentation_timestamp_ns();
                match item.frame {
                    MediaFrame::Video { .. } => video = Some(time),
                    MediaFrame::Audio { .. } => audio = Some(time),
                    _ => {}
                }
            }
        })
        .await
        .expect("RTSP replay timed out");
        assert_eq!(video, Some(0), "{transport:?}");
        assert!(
            audio.unwrap().abs_diff(PHASE_NS) <= 16_000,
            "{transport:?}: {audio:?}"
        );
        stop.send(ClientControl::Stop).await.unwrap();
        finish(task).await;
    }
    publisher.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_rtsp_udp_unicast_multicodec_e2e() {
    let env = TestRtspEnv::start().await;
    let udp_cfg = RtspClientConfig {
        engine: RtspClientEngineConfig {
            transport: RtspTransportPreference::UdpUnicast,
            ..Default::default()
        },
        ..Default::default()
    };

    for (slug, codec) in [
        ("udp_hevc", VideoCodecCommon::HEVC),
        ("udp_av1", VideoCodecCommon::AV1),
        ("udp_vp9", VideoCodecCommon::VP9),
        ("udp_vp8", VideoCodecCommon::VP8),
    ] {
        let url = format!("rtsp://{}/live/{slug}", env.addr);
        let play_tap = MemoryTap::new();

        let (pub_tx, mut pub_handle) =
            start_publisher(&url, RtspClient::new(udp_cfg.clone()), None);
        let mut seq = build_codec_opus_sequence(codec);
        let heartbeat_pair = seq.split_off(4);
        send_frames(&pub_tx, seq).await;
        tokio::select! {
            () = env.wait_for(slug, both_tracks) => {}
            publication = &mut pub_handle => {
                let report = publication.expect("RTSP publisher task panicked").unwrap_or_else(|err| {
                    panic!("UDP publisher for {codec:?} failed: {}", yams_diagnostics::DiagnosticReport::capture(&err))
                });
                panic!("UDP publisher for {codec:?} ended before track configuration, RTP packets={}, frames={}", report.rtp_packets_sent, report.frames_published);
            }
        }
        let (mut play_rx, mut play_handle) = start_player(
            &url,
            RtspClient::new(udp_cfg.clone()).with_tap(play_tap.clone()),
            None,
        );

        // Keep publishing until both tracks arrive, even under heavy test concurrency.
        let pump = async {
            let mut next_ts_ms = 40;
            loop {
                for mut frame in heartbeat_pair.iter().cloned() {
                    frame.set_decode_timestamp_ms(next_ts_ms);
                    frame.set_presentation_timestamp_ms(next_ts_ms);
                    pub_tx.send(frame).await.unwrap();
                }
                next_ts_ms += 40;
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        };
        tokio::select! {
            () = wait_for_video_and_opus(&mut play_rx, codec, &mut play_handle) => {}
            _ = pump => unreachable!(),
        }
        drop(pub_tx);
        let publish = finish(pub_handle).await;
        let playback = finish(play_handle).await;
        assert!(publish.play_started_ms.is_none());
        assert!(publish.tracks.iter().all(|t| !t.transport.rtcp_mux()));
        assert!(playback.play_started_ms.is_some());
        assert!(playback.udp_fallback.is_none());
        for track in &playback.tracks {
            assert!(track.transport.rtcp_mux());
            let p = track.progress;
            assert!(p.first_datagram_ms.is_some() && p.first_rtp_ms.is_some());
            assert!(p.rtp_packets_accepted > 0 && p.rtp_packets_accepted <= p.rtp_packets_received);
            assert!(p.first_sample_ms.is_some() && p.first_random_access_ms.is_some());
        }
        for report in [publish, playback] {
            assert_eq!(report.tracks.len(), 2, "codec={codec:?}");
            assert!(
                report
                    .tracks
                    .iter()
                    .all(|t| matches!(t.transport, RtspNegotiatedTransport::UdpUnicast { .. })),
                "codec={codec:?}"
            );
        }
        assert!(
            play_tap.snapshot().iter().any(|(_, ev)| matches!(
                ev,
                TapEvent::TransportUnit {
                    kind: TapTransportKind::Rtp {
                        transport: RtpWireTransport::Udp { .. },
                        ..
                    },
                    ..
                }
            )),
            "missing Udp RtpWireTransport tap for {codec:?}"
        );
    }
}

#[tokio::test]
async fn recording_cancellation_during_first_batch_does_not_submit_the_rest_of_a_large_frame() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use client_utils::{errors::ClientUtilsError, sink::ClientControl, tap::WireTap};
    use codec_common::video::VideoFrameUnit;
    use media_core::MediaFrame;
    use rtsp_client::errors::RtspClientError;

    struct InterruptOnFirstRtp<F> {
        packetized: Arc<AtomicUsize>,
        interrupt: F,
    }
    impl<F: FnMut() + Send + 'static> WireTap for InterruptOnFirstRtp<F> {
        const ENABLED: bool = true;

        fn on_event(&mut self, _: std::time::Instant, event: TapEvent) {
            if matches!(
                event,
                TapEvent::TransportUnit {
                    direction: TapDir::Tx,
                    kind: TapTransportKind::Rtp { .. },
                    ..
                }
            ) && self.packetized.fetch_add(1, Ordering::Relaxed) == 0
            {
                (self.interrupt)();
            }
        }
    }

    let env = TestRtspEnv::start().await;
    let mut seq = build_codec_opus_sequence(VideoCodecCommon::VP8);
    let MediaFrame::Video {
        payload: VideoFrameUnit::Vp8 { frame },
        ..
    } = &mut seq[2]
    else {
        panic!()
    };
    let mut large = frame.to_vec();
    large.resize(512 * 1024, 0x77);
    *frame = large.into();

    // Hard CancellationToken cancellation returns Err(Cancelled) after the first 32-packet batch.
    let url = format!("rtsp://{}/live/cancel-batch", env.addr);
    let config = RtspClientConfig::default();
    let packetized = Arc::new(AtomicUsize::new(0));
    let cancel = config.session.cancellation.clone();
    let tap = InterruptOnFirstRtp {
        packetized: packetized.clone(),
        interrupt: move || cancel.cancel(),
    };
    let (tx, task) = start_publisher(&url, RtspClient::new(config).with_tap(tap), None);
    send_frames(&tx, seq.clone()).await;
    let err = tokio::time::timeout(Duration::from_secs(4), task)
        .await
        .expect("RTSP client timed out")
        .expect("RTSP client task panicked")
        .expect_err("hard cancellation must return Err(Cancelled)");
    assert!(matches!(
        err,
        RtspClientError::ClientUtils(ClientUtilsError::Cancelled)
    ));
    assert_eq!(packetized.load(Ordering::Relaxed), 32);

    // WireTap runs during packetization. A queued Stop must win before
    // the first transport write. The separate session test triggers Stop
    // after TCP has accepted the 32nd packet and checks the final SR.
    let url = format!("rtsp://{}/live/stop-batch", env.addr);
    let (ctrl_tx, ctrl_rx) = tokio::sync::mpsc::channel(1);
    let packetized = Arc::new(AtomicUsize::new(0));
    let tap = InterruptOnFirstRtp {
        packetized: packetized.clone(),
        interrupt: move || ctrl_tx.try_send(ClientControl::Stop).unwrap(),
    };
    let (tx, task) = start_publisher(&url, RtspClient::default().with_tap(tap), Some(ctrl_rx));
    send_frames(&tx, seq.clone()).await;
    let report = finish(task).await;
    assert_eq!(packetized.load(Ordering::Relaxed), 32);
    assert_eq!(report.rtp_packets_sent, 0);
    assert_eq!(report.frames_published, 0);

    // A normal source EOF, by contrast, must wait for all remaining batches.
    let url = format!("rtsp://{}/live/drain-batches", env.addr);
    let (tx, task) = start_publisher(&url, RtspClient::default(), None);
    send_frames(&tx, seq).await;
    drop(tx);
    let complete = finish(task).await;
    assert!(complete.rtp_packets_sent > 32);
    assert_eq!(complete.frames_published, 4);
}

fn mp3_silence() -> tokio_util::bytes::Bytes {
    // First 48 kHz mono silence frame from FFmpeg/libmp3lame at 32 kb/s.
    let mut mp3 = vec![0x55; 96];
    mp3[..29].copy_from_slice(&[
        0xff, 0xfb, 0x14, 0xc4, 0, 3, 0xc0, 0, 1, 0xa4, 0, 0, 0, 0x20, 0, 0, 0x34, 0x80, 0, 0, 4,
        0x4c, 0x41, 0x4d, 0x45, 0x34, 0x2e, 0x31, 0x55,
    ]);
    mp3.into()
}

#[tokio::test]
async fn fragmented_mp4_audio_hint_keeps_announce_open_for_delayed_mp3() {
    use codec_common::{
        FrameType,
        audio::{AudioConfig, AudioFrameInfo},
    };
    use media_core::MediaFrame;

    let env = TestRtspEnv::start().await;
    let url = format!("rtsp://{}/live/mixed_hint", env.addr);
    let (tx, task) = start_publisher(&url, RtspClient::default(), None);
    let mut initial = build_h264_aac_fua_sequence();
    let MediaFrame::Metadata { metadata, .. } = &mut initial[0] else {
        panic!("expected stream metadata")
    };
    metadata.audio_codec = None;
    metadata.audio_sample_rate = Some(48_000);
    for i in [0, 1, 3] {
        tx.send(initial[i].clone()).await.unwrap();
    }
    // The first audio sample is in a later fragment, past the ordinary
    // companion discovery timer. No Layer III declaration was available yet.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let payload = mp3_silence();
    let codec = AudioCodecCommon::MP3;
    let config = AudioConfig::from_inband_frame(codec, payload.clone()).unwrap();
    let format = config.audio_format().unwrap();
    tx.send(MediaFrame::audio_config(45_000_000, config).unwrap())
        .await
        .unwrap();
    tx.send(MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            codec,
            FrameType::CodedFrames,
            format.sample_rate,
            format.sample_format,
            format.channels,
            45_000_000,
        ),
        payload,
    })
    .await
    .unwrap();
    env.wait_for("mixed_hint", both_tracks).await;
    drop(tx);
    assert_eq!(finish(task).await.tracks.len(), 2);
}

#[tokio::test]
async fn record_rejects_an_unannounced_audio_configuration_or_sample() {
    let env = TestRtspEnv::start().await;
    for (i, configuration) in [(2, true), (4, false)] {
        let name = format!("late_audio_{i}");
        let url = format!("rtsp://{}/live/{name}", env.addr);
        let frames = build_h264_aac_fua_sequence();
        let (tx, task) = start_publisher(&url, RtspClient::default(), None);
        tx.send(frames[1].clone()).await.unwrap();
        tx.send(frames[3].clone()).await.unwrap();
        env.wait_for(&name, |stream| stream.video_config.is_some())
            .await;
        tx.send(frames[i].clone()).await.unwrap();
        drop(tx);
        let result = tokio::time::timeout(Duration::from_secs(4), task)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            result, Err(RtspClientError::UnannouncedTrack { codec, configuration: got })
                if codec == AudioCodecCommon::AAC.get_codec_name() && got == configuration
        ));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inband_audio_tracks_survive_record_and_play_without_a_synthetic_sequence_header() {
    use codec_common::{
        FrameType,
        audio::{AudioConfig, AudioFrameInfo},
    };
    use media_core::MediaFrame;
    use tokio_util::bytes::Bytes;

    let ac3 = Bytes::from_static(include_bytes!("../../../../codec/ac3/tests/surround.ac3"));
    let env = TestRtspEnv::start().await;
    for (name, codec, payload, interval, transport) in [
        (
            "mpa",
            AudioCodecCommon::MP3,
            mp3_silence(),
            24_000_000,
            RtspTransportPreference::TcpInterleaved,
        ),
        (
            "ac3",
            AudioCodecCommon::AC3,
            ac3,
            32_000_000,
            RtspTransportPreference::UdpUnicast,
        ),
    ] {
        let url = format!("rtsp://{}/live/{name}", env.addr);
        let config = AudioConfig::from_inband_frame(codec, payload.clone()).unwrap();
        let format = config.audio_format().unwrap();
        let client = RtspClientConfig {
            engine: RtspClientEngineConfig {
                transport,
                rtp_mtu: 72, // Force fragmentation on RECORD.
                ..Default::default()
            },
            ..Default::default()
        };
        let sample = |i| MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                codec,
                FrameType::CodedFrames,
                format.sample_rate,
                format.sample_format,
                format.channels,
                interval * i,
            ),
            payload: payload.clone(),
        };
        let (frames, publisher) = start_publisher(&url, RtspClient::new(client.clone()), None);
        frames.send(sample(0)).await.unwrap();
        env.wait_for(name, |stream| {
            stream.audio_config.is_some() && stream.video_config.is_none()
        })
        .await;
        let (mut received, player) = start_player(&url, RtspClient::new(client), None);
        env.wait_for(name, subscribed).await;
        for i in 1..=4 {
            frames.send(sample(i)).await.unwrap();
        }
        tokio::time::timeout(Duration::from_secs(4), async {
            let first = received.next().await.unwrap().frame;
            let MediaFrame::AudioConfig {
                config: actual,
                audio_format,
                ..
            } = first
            else {
                panic!("{name} did not deliver its configuration first");
            };
            assert!(config.same_stream_config(&actual));
            assert_eq!(format, audio_format);
            for i in 0..=1 {
                let MediaFrame::Audio {
                    frame_info,
                    payload: actual,
                } = received.next().await.unwrap().frame
                else {
                    panic!("{name} emitted a duplicate configuration");
                };
                assert_eq!(frame_info.codec_id, codec);
                assert_eq!(frame_info.format, format);
                assert_eq!(frame_info.timestamp_nano, i * interval);
                assert_eq!(actual, payload);
            }
        })
        .await
        .expect("audio-only playback timed out");
        drop(frames);
        assert!(finish(publisher).await.frames_published >= 3);
        assert!(finish(player).await.frames_received >= 3);
    }
}
