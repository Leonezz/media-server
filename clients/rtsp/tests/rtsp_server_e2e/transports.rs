use std::time::Duration;

use client_utils::{
    sink::frame_channel,
    tap::{
        MemoryTap, RtpWireTransport, TapDir, TapEvent, TapHandshakeEvent, TapQosEvent,
        TapSignalingEvent, TapTransportKind,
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
        assert_eq!(report.negotiated_transports.len(), 2);
        assert!(
            report
                .negotiated_transports
                .iter()
                .all(|t| matches!(t, RtspNegotiatedTransport::TcpInterleaved { .. }))
        );
    }
    assert!(pub_report.frames_published >= 5);
    assert!(play_report.frames_received >= 5);

    while let Some(item) = play_rx.next().await {
        received.push(item);
    }
    assert_eq!(received.len() as u64, play_report.frames_received);
    assert!(received.iter().any(|item| {
        item.frame.video_codec_id() == Some(VideoCodecCommon::AVC)
            && item.frame.is_video_key_frame()
            && item.frame.payload_bytes_len() >= 9_000
    }));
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

        let (pub_tx, pub_handle) = start_publisher(&url, RtspClient::new(udp_cfg.clone()), None);
        let mut seq = build_codec_opus_sequence(codec);
        let heartbeat_pair = seq.split_off(4);
        send_frames(&pub_tx, seq).await;
        env.wait_for(slug, both_tracks).await;
        let (mut play_rx, play_handle) = start_player(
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
            () = wait_for_video_and_opus(&mut play_rx, codec) => {}
            _ = pump => unreachable!(),
        }
        drop(pub_tx);
        for report in [finish(pub_handle).await, finish(play_handle).await] {
            assert_eq!(report.negotiated_transports.len(), 2, "codec={codec:?}");
            assert!(
                report
                    .negotiated_transports
                    .iter()
                    .all(|t| matches!(t, RtspNegotiatedTransport::UdpUnicast { .. })),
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
    use tokio_util::sync::CancellationToken;

    struct CancelOnRtp {
        cancel: CancellationToken,
        rtp_sent: Arc<AtomicUsize>,
    }
    impl WireTap for CancelOnRtp {
        const ENABLED: bool = true;

        fn on_event(&mut self, _: std::time::Instant, event: TapEvent) {
            if matches!(
                event,
                TapEvent::TransportUnit {
                    direction: TapDir::Tx,
                    kind: TapTransportKind::Rtp { .. },
                    ..
                }
            ) {
                self.rtp_sent.fetch_add(1, Ordering::Relaxed);
                self.cancel.cancel();
            }
        }
    }

    struct StopControlOnRtp(tokio::sync::mpsc::Sender<ClientControl>);
    impl WireTap for StopControlOnRtp {
        const ENABLED: bool = true;

        fn on_event(&mut self, _: std::time::Instant, event: TapEvent) {
            if matches!(
                event,
                TapEvent::TransportUnit {
                    direction: TapDir::Tx,
                    kind: TapTransportKind::Rtp { .. },
                    ..
                }
            ) {
                let _ = self.0.try_send(ClientControl::Stop);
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
    let rtp_sent = Arc::new(AtomicUsize::new(0));
    let tap = CancelOnRtp {
        cancel: config.session.cancellation.clone(),
        rtp_sent: rtp_sent.clone(),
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
    assert_eq!(rtp_sent.load(Ordering::Relaxed), 32);

    // Requested ClientControl::Stop also stops after the first 32-packet batch and returns Ok(report).
    let url = format!("rtsp://{}/live/stop-batch", env.addr);
    let (ctrl_tx, ctrl_rx) = tokio::sync::mpsc::channel(1);
    let (tx, task) = start_publisher(
        &url,
        RtspClient::default().with_tap(StopControlOnRtp(ctrl_tx)),
        Some(ctrl_rx),
    );
    send_frames(&tx, seq.clone()).await;
    let report = finish(task).await;
    assert_eq!(report.rtp_packets_sent, 32);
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
