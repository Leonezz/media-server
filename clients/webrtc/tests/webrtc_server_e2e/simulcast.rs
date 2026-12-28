//! RID switching at keyframes and continued media after UDP rebinding.
use ice_formats::IceMode;
use std::time::Duration;

use client_utils::{
    sink::{ClientControl, frame_channel},
    tap::{MemoryTap, TapDir, TapEvent, TapHandshakeEvent, TapSignalingEvent},
};
use codec_common::video::VideoFrameUnit;
use futures::StreamExt;
use media_core::MediaFrame;
use rtp_formats::payload_types::{RtpAudioCodec, RtpVideoCodec};
use tokio::{
    sync::mpsc,
    time::{sleep, timeout},
};
use webrtc_client::client::{WebRtcClient, WebRtcClientConfig, WebRtcControl, WhipPublishSpec};
use webrtc_proto::negotiate::WhipSimulcastLayerSpec;
use wire_codec::WireEncode;

use super::{
    environment::{Player, TestWebRtcEnv},
    media::{make_opus_frame, simulcast_generator},
};

pub(super) async fn layer_switch_and_udp_restart() {
    let env = TestWebRtcEnv::start(IceMode::Lite, true, Vec::new(), None).await;
    let whip_url = env.whip_url("live", "sim_and_restart");
    let whep_url = env.whep_url("live", "sim_and_restart");

    let make_h264_frame = simulcast_generator();

    let (kf_req_tx, mut kf_req_rx) = mpsc::channel::<Option<String>>(8);
    let spec = WhipPublishSpec {
        stream_id: Some("sim-cam".to_owned()),
        video_codec: Some(RtpVideoCodec::H264),
        video_fmtp: None,
        simulcast_layers: vec![
            WhipSimulcastLayerSpec::new("h", 0x1100_0001, Some(0x1100_0002)).with_resolution(
                1280,
                720,
                Some(2_500_000),
            ),
            WhipSimulcastLayerSpec::new("m", 0x2200_0001, Some(0x2200_0002)).with_resolution(
                640,
                360,
                Some(800_000),
            ),
            WhipSimulcastLayerSpec::new("l", 0x3300_0001, Some(0x3300_0002)).with_resolution(
                320,
                192,
                Some(250_000),
            ),
        ],
        audio_codec: Some(RtpAudioCodec::Opus),
        aac: None,
        keyframe_request_tx: Some(kf_req_tx),
    };

    let pub_client = WebRtcClient::new(WebRtcClientConfig::default());
    let play_tap = MemoryTap::new();
    let play_client = WebRtcClient::new(WebRtcClientConfig::default()).with_tap(play_tap.clone());

    let (pub_tx, pub_rx) = mpsc::channel(128);
    let (pub_ctrl_tx, pub_ctrl_rx) = mpsc::channel::<WebRtcControl>(8);
    let pub_handle = tokio::spawn(async move {
        pub_client
            .push_with_spec(&whip_url, spec, pub_rx, Some(pub_ctrl_rx))
            .await
    });

    let (play_sink, mut play_rx) = frame_channel(128);
    let player = Player::start(
        play_client,
        whep_url,
        play_sink,
        8,
        |client, url, sink, rx| Box::pin(client.pull_with_webrtc_control(url, sink, Some(rx))),
    );

    // 1. Pump `h` & `l` Simulcast layers until WHEP initially receives `h` (`LAYER_H_*`)
    let mut ts_ms = 0u64;
    let mut step = 0u64;
    let mut tick = tokio::time::interval(Duration::from_millis(25));
    let saw_h = timeout(Duration::from_secs(8), async {
        loop {
            tokio::select! {
                maybe_item = play_rx.next() => {
                    let Some(item) = maybe_item else { return false; };
                    if let MediaFrame::Video {
                        payload: VideoFrameUnit::H264 { nal_units },
                        ..
                    } = item.frame
                        && nal_units.iter().any(|n| {
                            n.encode_to_bytes()
                                .unwrap()
                                .windows(8)
                                .any(|w| w == b"LAYER_H_" || w == b"LAYER_H")
                        })
                    {
                        return true;
                    }
                }
                _ = tick.tick() => {
                    let is_idr = step % 4 == 0;
                    let _ = pub_tx.try_send(make_h264_frame("h", ts_ms, is_idr, b"LAYER_H_LIVE"));
                    let _ = pub_tx.try_send(make_h264_frame("l", ts_ms, is_idr, b"LAYER_L_INIT"));
                    let _ = pub_tx.try_send(make_opus_frame(ts_ms, 10));
                    ts_ms += 20;
                    step += 1;
                }
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(
        saw_h,
        "WHEP subscriber must initially receive `h` Simulcast layer"
    );

    let play_ctrl_tx = player.control();

    // Drain stale keyframe notifications before switching to `"l"`
    while kf_req_rx.try_recv().is_ok() {}

    // 2. Switch WHEP subscriber to `"l"` via ClientControl::SelectLayer("l")
    play_ctrl_tx
        .send(WebRtcControl::Client(ClientControl::SelectLayer(
            "l".to_owned(),
        )))
        .await
        .unwrap();

    let requested_rid = timeout(Duration::from_secs(4), async {
        while let Some(rid) = kf_req_rx.recv().await {
            if rid.as_deref() == Some("l") {
                return Some("l");
            }
        }
        None
    })
    .await
    .ok()
    .flatten();
    assert_eq!(
        requested_rid,
        Some("l"),
        "WHIP publisher must receive targeted RTCP PLI for Simulcast layer `l`"
    );

    // Publish fresh `l` IDR + follow-up P-frames -> WHEP must seamlessly switch to `LAYER_L_*`!
    ts_ms += 20;
    pub_tx
        .send(make_h264_frame("h", ts_ms, false, b"LAYER_H_IGNORED"))
        .await
        .unwrap();
    pub_tx
        .send(make_h264_frame("l", ts_ms, true, b"LAYER_L_SWITCHED"))
        .await
        .unwrap();
    pub_tx.send(make_opus_frame(ts_ms, 20)).await.unwrap();

    let saw_l = timeout(Duration::from_secs(6), async {
        loop {
            tokio::select! {
                maybe_item = play_rx.next() => {
                    let Some(item) = maybe_item else { return false; };
                    if let MediaFrame::Video {
                        payload: VideoFrameUnit::H264 { nal_units },
                        ..
                    } = item.frame
                        && nal_units.iter().any(|n| {
                            n.encode_to_bytes()
                                .unwrap()
                                .windows(12)
                                .any(|w| w == b"LAYER_L_SWIT" || w == b"LAYER_L_POST")
                        })
                    {
                        return true;
                    }
                }
                _ = tick.tick() => {
                    ts_ms += 20;
                    let _ = pub_tx.try_send(make_h264_frame("h", ts_ms, false, b"LAYER_H_IGNORED"));
                    let _ = pub_tx.try_send(make_h264_frame("l", ts_ms, false, b"LAYER_L_POST"));
                    let _ = pub_tx.try_send(make_opus_frame(ts_ms, 21));
                }
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(saw_l, "WHEP subscriber must switch to `l` Simulcast layer");

    // 3. Trigger live Zero-Downtime UDP Port Rebind + RFC 9725 ICE Restart on WHEP subscriber!
    play_ctrl_tx
        .send(WebRtcControl::RebindUdpAndRestart)
        .await
        .unwrap();

    let mut post_restart_step = 0u64;
    let mut renominated = false;
    const AFTER_RESTART: &[u8] = b"AFTER_ICE_RESTART";
    let saw_post_restart = timeout(Duration::from_secs(6), async {
        loop {
            tokio::select! {
                maybe_item = play_rx.next() => {
                    let Some(item) = maybe_item else { return false; };
                    if let MediaFrame::Video {
                            payload: VideoFrameUnit::H264 { nal_units },
                            ..
                        } = item.frame
                        && nal_units.iter().any(|n| {
                            n.encode_to_bytes()
                                .unwrap()
                                .windows(AFTER_RESTART.len())
                                .any(|w| w == AFTER_RESTART)
                        })
                    {
                        return true;
                    }
                }
                _ = tick.tick() => {
                    ts_ms += 20;
                    let is_idr = post_restart_step % 4 == 0;
                    // This client controls a Lite peer. Wait for a successful
                    // nomination after the response before publishing the marker.
                    if !renominated {
                        renominated = play_tap.snapshot().iter().skip_while(|(_, event)| !matches!(
                            event, TapEvent::Signaling(TapSignalingEvent::Sdp {
                                kind: "ice-restart-response", direction: TapDir::Rx, ..
                            })
                        )).any(|(_, event)| matches!(
                            event, TapEvent::Handshake(TapHandshakeEvent::IcePairCheck {
                                nominated: true, ..
                            })
                        ));
                    }
                    let _ = pub_tx.try_send(make_h264_frame(
                        "l",
                        ts_ms,
                        is_idr,
                        if renominated { AFTER_RESTART } else { b"AWAITING_NOMINATION" },
                    ));
                    let _ = pub_tx.try_send(make_opus_frame(ts_ms, 30));
                    post_restart_step += 1;
                }
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(
        saw_post_restart,
        "WHEP subscriber must receive new video after the restart response and re-nomination"
    );

    // Also test resetting layer selection back to automatic (`DELETE /layer`)
    play_ctrl_tx.send(WebRtcControl::AutoLayer).await.unwrap();
    sleep(Duration::from_millis(30)).await;

    let _ = play_ctrl_tx
        .send(WebRtcControl::Client(ClientControl::Stop))
        .await;
    let _ = pub_ctrl_tx
        .send(WebRtcControl::Client(ClientControl::Stop))
        .await;
    let report = player.join().await;
    assert_eq!(report.fixed_layer.confirmed, 1);
    assert_eq!(report.fixed_layer.video_delivered, 1);
    assert_eq!(report.ice_restarts_started, 1);
    assert_eq!(report.ice_restarts, 1);
    assert_eq!(report.ice_restarts_renominated, 1);
    assert_eq!(report.ice_restarts_video_delivered, 1);
    pub_handle.await.unwrap().unwrap();

    let events = play_tap.snapshot();
    assert!(events.iter().any(|(_, ev)| matches!(
        ev,
        TapEvent::Signaling(TapSignalingEvent::Sdp {
            kind: "ice-restart-request",
            direction: TapDir::Tx,
            ..
        })
    )));
    assert!(events.iter().any(|(_, ev)| matches!(
        ev,
        TapEvent::Signaling(TapSignalingEvent::Sdp {
            kind: "ice-restart-response",
            direction: TapDir::Rx,
            ..
        })
    )));
    env.tasks.shutdown().await;
}
