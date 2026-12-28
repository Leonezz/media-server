//! Audio loopback fixtures. Complete each DTLS handshake before measuring
//! delivery so signaling failures cannot look like missing audio.
use std::time::{Duration, Instant};

use client_utils::{
    sink::{ClientControl, frame_channel},
    tap::{MemoryTap, TapDir, TapEvent, TapHandshakeEvent, TapSignalingEvent, WireTap},
};
use futures::{
    StreamExt,
    stream::{self, BoxStream},
};
use stream_center::gop::MediaFrame;
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time,
};
use webrtc_client::{
    client::{IceTransportPolicy, WebRtcClient, WebRtcClientConfig, WhepSignalingMode},
    errors::WebRtcClientResult,
};

use super::services;

fn make_test_opus_frame(ts_ms: u64, payload: &[u8]) -> stream_center::gop::MediaFrame {
    use codec_common::{
        FrameType,
        audio::{AudioCodecCommon, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate},
    };
    // Code 0, stereo, 20 ms at 48 kHz. The rest is a transport marker.
    let mut packet = vec![0xfc];
    packet.extend_from_slice(payload);
    stream_center::gop::MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::OPUS,
            FrameType::CodedFrames,
            SampleRate::Hz48000,
            SampleFormat::S16,
            ChannelLayout::Stereo,
            ts_ms * 1_000_000,
        ),
        payload: packet.into(),
    }
}

/// Seed complete GOPs before opening WHEP and then stop publishing. A client
/// that drains the replay while waiting for ICE/DTLS cannot pass by requesting
/// a fresh keyframe. Opus markers identify which GOP made it to the sink.
#[tokio::test]
async fn replay_preserves_gop_prefix_and_av_phase_in_both_offer_modes() {
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        audio::{AudioConfig, OpusConfig},
        video::{VideoCodecCommon, VideoFrameInfo, VideoFrameUnit},
    };
    use stream_center::{
        events::{PublishRequest, SubscribeRequest},
        stream_source::{PlayProtocol, PublishProtocol},
    };
    use stream_types::StreamIdentifier;

    let services = services::start().await;
    let (sps, pps, idr, _, video_config) = super::h264::make_test_video_config();
    let audio_config = AudioConfig::Opus(OpusConfig::default());
    const AUDIO_PHASE_MS: u64 = 17;
    let gop = |index: u8| {
        let pts = 1000 + 500 * u64::from(index);
        [
            MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_ms(pts),
                ),
                payload: VideoFrameUnit::H264 {
                    nal_units: vec![sps.clone(), pps.clone(), idr.clone()],
                },
            },
            make_test_opus_frame(pts + AUDIO_PHASE_MS, &[index]),
        ]
    };
    for mode in [
        WhepSignalingMode::ClientOffer,
        WhepSignalingMode::ServerOffer,
    ] {
        let id = StreamIdentifier::new("live".into(), "gop-phase".into()).unwrap();
        let publisher = services
            .center
            .publish(PublishRequest::new(PublishProtocol::RTMP, id.clone()))
            .await
            .unwrap();
        let mut witness = services
            .center
            .subscribe(SubscribeRequest::current(
                PlayProtocol::RTMP,
                id,
                Default::default(),
            ))
            .await
            .unwrap();
        for frame in [
            MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(video_config.clone()),
                layer_id: None,
            },
            MediaFrame::AudioConfig {
                timestamp_nano: 0,
                audio_format: audio_config.audio_format().unwrap(),
                config: Box::new(audio_config.clone()),
            },
        ]
        .into_iter()
        .chain(gop(0))
        .chain(gop(1))
        {
            publisher.send(frame).await.unwrap();
        }
        // A send acknowledges ingress. Wait for actual application to the
        // timeline, independently of how the runtime schedules the source.
        time::timeout(Duration::from_secs(5), async {
            loop {
                if let MediaFrame::Audio { payload, .. } = witness.recv().await.unwrap().unwrap()
                    && payload.as_ref() == [0xfc, 1]
                {
                    break;
                }
            }
        })
        .await
        .expect("last cached GOP not applied");
        witness.close().await.unwrap();

        for (query, expected) in [
            ("", &[1u8][..]),
            ("?replayGops=1", &[1][..]),
            ("?replayGops=2", &[0, 1][..]),
            ("?replayGops=100", &[0, 1][..]),
            ("?replayGops=0", &[2][..]),
        ] {
            let url = format!(
                "http://127.0.0.1:{}/webrtc/v1/whep/live/gop-phase{query}",
                services.port
            );
            let client = WebRtcClient::new(WebRtcClientConfig {
                whep_mode: mode,
                ..Default::default()
            });
            let (tx, mut output) = mpsc::channel(32);
            let player = Peer::connect("WHEP replay", |tap, rx| async move {
                client.with_tap(tap).pull(&url, tx, Some(rx)).await
            })
            .await;
            if query == "?replayGops=0" {
                for frame in gop(2) {
                    publisher.send(frame).await.unwrap();
                }
            }
            let mut video = Vec::new();
            let mut audio = Vec::new();
            let mut saw_config = false;
            time::timeout(Duration::from_secs(5), async {
                while video.len() < expected.len() || audio.len() < expected.len() {
                    let frame = output.recv().await.expect("WHEP ended before replay");
                    let time = frame.get_presentation_timestamp_ns();
                    match &frame {
                        MediaFrame::VideoConfig { .. } => saw_config = true,
                        MediaFrame::Video { .. } => {
                            assert!(saw_config && frame.is_video_key_frame());
                            video.push(time);
                        }
                        MediaFrame::Audio { payload, .. } => {
                            assert_eq!(payload.as_ref(), [0xfc, expected[audio.len()]]);
                            audio.push(time);
                        }
                        _ => {}
                    }
                }
            })
            .await
            .unwrap_or_else(|_| panic!("missing replay for {mode:?} {query}: {video:?} {audio:?}"));
            for (i, (&v, &a)) in video.iter().zip(&audio).enumerate() {
                assert_eq!(v, i as u64 * 500_000_000);
                // Combined half-tick rounding at 90 kHz and 48 kHz plus
                // conversion of the NTP fraction to nanoseconds.
                assert!(
                    a.abs_diff(v + AUDIO_PHASE_MS * 1_000_000) <= 16_000,
                    "wrong phase for {mode:?} {query}: {video:?} {audio:?}"
                );
            }
            let report = player.stop().await;
            assert!(
                matches!(report.rtp_sync,
                    Some(client_utils::sink::RtpSync::Aligned { audio_minus_video_ns })
                        if audio_minus_video_ns.abs_diff((AUDIO_PHASE_MS * 1_000_000) as i64) <= 16_000
                ),
                "{mode:?} {query}: {:?}",
                report.rtp_sync
            );
        }
        publisher.close().await.unwrap();
    }
    services.tasks.shutdown().await;
}

#[tokio::test]
async fn replay_burst_preserves_opus_lead_before_the_playout_budget() {
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        audio::{AudioConfig, OpusConfig},
        video::{VideoCodecCommon, VideoFrameInfo, VideoFrameUnit},
    };
    use stream_center::{
        events::{PublishRequest, SubscribeRequest},
        stream_source::{PlayProtocol, PublishProtocol},
    };
    use stream_types::StreamIdentifier;

    let services = services::start().await;
    let id = StreamIdentifier::new("live".into(), "gop-burst".into()).unwrap();
    let publisher = services
        .center
        .publish(PublishRequest::new(PublishProtocol::RTMP, id.clone()))
        .await
        .unwrap();
    let mut witness = services
        .center
        .subscribe(SubscribeRequest::current(
            PlayProtocol::RTMP,
            id,
            Default::default(),
        ))
        .await
        .unwrap();
    let (sps, pps, idr, _, video_config) = super::h264::make_test_video_config();
    let audio_config = AudioConfig::Opus(OpusConfig::default());
    publisher
        .send(MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(video_config),
            layer_id: None,
        })
        .await
        .unwrap();
    publisher
        .send(MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: audio_config.audio_format().unwrap(),
            config: Box::new(audio_config),
        })
        .await
        .unwrap();
    // An unpaced 100-GOP response contains more frames than the receiver
    // can hold for SR. The audio leads the first picture by 312/48000 s.
    // Decode each IDR first so the mixer doesn't put the leading audio
    // in a separate GOP that falls out of the requested 100-GOP window.
    const LEAD_NS: u64 = 6_500_000;
    const GOP_COUNT: u8 = 100;
    let audio_time = |index: u8| 1000 + 20 * u64::from(index);
    let mut wait_for_audio = async |index: u8| {
        time::timeout(Duration::from_secs(5), async {
            loop {
                if let MediaFrame::Audio { payload, .. } = witness.recv().await.unwrap().unwrap() {
                    assert_eq!(payload.as_ref(), [0xfc, index]);
                    break;
                }
            }
        })
        .await
        .expect("GOP not applied");
    };
    for i in 0..GOP_COUNT {
        let audio_ms = audio_time(i);
        let dts_ns = audio_ms * 1_000_000;
        publisher
            .send(MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::new(dts_ns + LEAD_NS, dts_ns),
                ),
                payload: VideoFrameUnit::H264 {
                    nal_units: vec![sps.clone(), pps.clone(), idr.clone()],
                },
            })
            .await
            .unwrap();
        publisher
            .send(make_test_opus_frame(audio_ms, &[i]))
            .await
            .unwrap();
        // The next IDR releases the preceding audio from the mix window.
        if i > 0 {
            wait_for_audio(i - 1).await;
        }
    }
    wait_for_audio(GOP_COUNT - 1).await;
    witness.close().await.unwrap();
    // An audio-only marker extends the last GOP without evicting the first.
    // Use a different live marker for each session on the same publication.
    for (mode, live_marker) in [
        (WhepSignalingMode::ClientOffer, GOP_COUNT),
        (WhepSignalingMode::ServerOffer, GOP_COUNT + 1),
    ] {
        let url = format!(
            "http://127.0.0.1:{}/webrtc/v1/whep/live/gop-burst?replayGops={GOP_COUNT}",
            services.port
        );
        let client = WebRtcClient::new(WebRtcClientConfig {
            whep_mode: mode,
            session: client_utils::sink::SessionOptions::ordered(),
            ..Default::default()
        });
        let (tx, mut output) = mpsc::channel(256);
        let player = Peer::connect("WHEP burst", |mut tap, rx| async move {
            let (remote, applied) = oneshot::channel();
            tap.remote_description = Some(remote);
            let client = client.with_tap(tap);
            let pull = client.pull(&url, tx, Some(rx));
            tokio::pin!(pull);
            tokio::select! {
                biased;
                res = applied => res.expect("WHEP remote description"),
                result = &mut pull => return result,
            }
            // Leave the server running with an admitted subscription while
            // the client deliberately stops driving ICE/DTLS. Draining the
            // cursor during this pause would consume the entire cached GOPs.
            time::sleep(Duration::from_millis(100)).await;
            pull.await
        })
        .await;
        let mut first_video = None;
        let mut last_audio = None;
        let mut sent_live = false;
        time::timeout(Duration::from_secs(5), async {
            while last_audio != Some(live_marker) {
                let frame = output.recv().await.expect("WHEP ended before live media");
                let pts = frame.get_presentation_timestamp_ns();
                match frame {
                    MediaFrame::Video { .. } => {
                        first_video.get_or_insert(pts);
                    }
                    MediaFrame::Audio { payload, .. } => {
                        let &[0xfc, index] = payload.as_ref() else {
                            panic!("unexpected Opus marker");
                        };
                        // RTP may lose packets. Delivered markers must be
                        // strictly ordered on one continuous media timeline.
                        if let Some(previous) = last_audio {
                            assert!(index > previous, "{mode:?}: {previous} then {index}");
                        } else {
                            assert_eq!(index, 0);
                        }
                        assert_eq!(pts, u64::from(index) * 20_000_000);
                        last_audio = Some(index);
                    }
                    _ => {}
                }
                if !sent_live && first_video.is_some() && last_audio.is_some() {
                    publisher
                        .send(make_test_opus_frame(
                            audio_time(live_marker),
                            &[live_marker],
                        ))
                        .await
                        .unwrap();
                    sent_live = true;
                }
            }
        })
        .await
        .expect("replay did not reach the live marker");
        let report = player.stop().await;
        assert!(
            first_video.unwrap().abs_diff(LEAD_NS) <= 16_000,
            "{mode:?}: {report:?}"
        );
        assert!(
            matches!(report.rtp_sync,
                Some(client_utils::sink::RtpSync::Aligned { audio_minus_video_ns })
                    if audio_minus_video_ns.abs_diff(-(LEAD_NS as i64)) <= 16_000
            ),
            "{mode:?}: {report:?}"
        );
    }
    publisher.close().await.unwrap();
    services.tasks.shutdown().await;
}

#[tokio::test]
async fn aac_hbr_audio_only_preserves_fragmented_access_units_in_both_offer_modes() {
    use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
    use codec_common::{
        FrameType,
        audio::{AudioCodecCommon, AudioConfig, AudioFrameInfo},
    };
    use stream_types::StreamIdentifier;
    use webrtc_proto::negotiate::AacHbrParameters;

    let services = services::start().await;
    for (name, mode, asc) in [
        ("aac-client", WhepSignalingMode::ClientOffer, [0x11, 0x90]),
        ("aac-server", WhepSignalingMode::ServerOffer, [0x12, 0x08]),
    ] {
        let url = |role| {
            format!(
                "http://127.0.0.1:{}/webrtc/v1/{role}/live/{name}",
                services.port
            )
        };
        let id = StreamIdentifier::new("live".into(), name.into()).unwrap();
        let audio = AudioConfig::from(AudioSpecificConfig::parse(&asc).unwrap());
        let format = audio.audio_format().unwrap();
        // Deliberately larger than either MTU. This is a transport sentinel,
        // not a claim that a decoder accepted an AAC bitstream.
        let payload: Vec<u8> = (0..3_117).map(|n| (n % 251) as u8).collect();
        let frame = |i: u64| MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::AAC,
                FrameType::CodedFrames,
                format.sample_rate,
                format.sample_format,
                format.channels,
                i * 1_024_000_000_000 / u64::from(format.sample_rate.as_hz()),
            ),
            payload: payload.clone().into(),
        };
        let (tx, frames) = mpsc::channel(16);
        tx.send(MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: format,
            config: Box::new(audio.clone()),
        })
        .await
        .unwrap();
        tx.send(frame(0)).await.unwrap();
        let whip = url("whip");
        let publisher = Peer::connect("WHIP AAC", |tap, rx| async move {
            WebRtcClient::new(WebRtcClientConfig {
                mtu: 700,
                ..Default::default()
            })
            .with_tap(tap)
            .push(&whip, frames, Some(rx))
            .await
        })
        .await;
        time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(config) = services.center.describe(&id).await.unwrap().audio_config {
                    assert!(config.same_stream_config(&audio));
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("missing AAC source configuration");
        let whep = format!("{}?tracks=audio&replayGops=0", url("whep"));
        let (sink, mut output) = mpsc::channel(16);
        let player = Peer::connect("WHEP AAC", |tap, rx| async move {
            WebRtcClient::new(WebRtcClientConfig {
                whep_mode: mode,
                whep_aac: (mode == WhepSignalingMode::ClientOffer)
                    .then(|| Box::new(AacHbrParameters::from_asc(&asc).unwrap())),
                want_video: false,
                ..Default::default()
            })
            .with_tap(tap)
            .pull(&whep, sink, Some(rx))
            .await
        })
        .await;
        time::timeout(Duration::from_secs(6), async {
            let mut tick = time::interval(Duration::from_millis(24));
            let mut next = 1;
            let mut timestamps = Vec::new();
            let mut configured = false;
            while timestamps.len() < 3 {
                tokio::select! {
                    sample = output.recv() => match sample.expect("AAC stream ended") {
                        MediaFrame::AudioConfig { config, .. } => {
                            assert!(config.same_stream_config(&audio));
                            configured = true;
                        }
                        MediaFrame::Audio { frame_info, payload: unit } => {
                            assert!(configured);
                            assert_eq!(frame_info.codec_id, AudioCodecCommon::AAC);
                            assert_eq!(frame_info.format.channels, format.channels);
                            assert_eq!(frame_info.format.sample_rate, format.sample_rate);
                            assert_eq!(unit.as_ref(), payload.as_slice());
                            timestamps.push(frame_info.timestamp_nano);
                        }
                        _ => panic!("unexpected non-AAC frame"),
                    },
                    _ = tick.tick() => {
                        tx.send(frame(next)).await.unwrap();
                        next += 1;
                    }
                }
            }
            for (i, pts) in timestamps.into_iter().enumerate() {
                let expected = i as u64 * 1_024_000_000_000 / u64::from(format.sample_rate.as_hz());
                assert!(pts.abs_diff(expected) <= 1, "{mode:?} {i} {pts} {expected}");
            }
        })
        .await
        .expect("missing reassembled AAC access units");
        let pull = player.stop().await;
        let push = publisher.stop().await;
        for report in [pull, push] {
            let pair = report.selected_ice_pair.expect("direct ICE pair");
            assert_eq!(pair.family, "ipv4");
            assert!(pair.nominated);
            assert!(report.offered.audio && report.selected().audio && !report.omitted().audio);
            assert!(!report.offered.video && !report.selected().video && !report.received.video);
        }
        assert!(pull.received.audio && !pull.packetized.audio);
        assert!(push.packetized.audio && !push.received.audio);
    }
    services.tasks.shutdown().await;
}

// The gate only delays resource authorization in this loopback service. With
// trickling disabled, the first resource operation is the publisher's PATCH.
// Neither the media driver nor the publishing task is paused.
#[derive(Debug)]
struct RestartGate {
    arrived: tokio::sync::Notify,
    resume: tokio::sync::Semaphore,
}

impl server_utils::auth::Authenticator for RestartGate {
    fn authenticate<'a>(
        &'a self,
        request: &'a server_utils::auth::AuthRequest<'_>,
    ) -> server_utils::auth::AuthFuture<'a> {
        use server_utils::auth::{AuthProtocol, Identity};
        let resource = request.meta.protocol == AuthProtocol::WebRtcResource;
        Box::pin(async move {
            if resource {
                self.arrived.notify_one();
                drop(self.resume.acquire().await.unwrap());
            }
            Ok(Identity::authenticated("loopback", "publisher"))
        })
    }
}

#[tokio::test]
async fn whip_rebind_keeps_opus_on_the_selected_path_during_a_delayed_patch() {
    use super::http::{extract_resource_id_from_tap, wait_for_session};
    use ice_formats::IceMode;
    use observability::ObservabilityHub;
    use server_utils::auth::{AdmissionService, RequireIdentity};
    use std::{net::Ipv4Addr, sync::Arc};
    use webrtc_client::client::{WebRtcControl, WhipProbe};
    use webrtc_server::config::{IceTcp, WebRtcServerConfig};

    for mode in [IceMode::Lite, IceMode::Full] {
        let gate = Arc::new(RestartGate {
            arrived: tokio::sync::Notify::new(),
            resume: tokio::sync::Semaphore::new(0),
        });
        let services = services::start_authorized(
            ObservabilityHub::with_defaults(),
            WebRtcServerConfig {
                ice_mode: mode,
                ice_tcp: IceTcp::Disabled,
                ..services::config()
            },
            AdmissionService::new(gate.clone(), Arc::new(RequireIdentity)),
            |http| http,
        )
        .await;
        let port = services.port;
        let config = WebRtcClientConfig {
            bind_address: Ipv4Addr::LOCALHOST.into(),
            transport_policy: IceTransportPolicy::UdpOnly,
            want_video: false,
            trickle_ice: false,
            ..Default::default()
        };
        let marker = |i: u8| make_test_opus_frame(u64::from(i) * 20, &[i]);
        let (input, frames) = mpsc::channel(32);
        input.send(marker(0)).await.unwrap();
        let (control, commands) = mpsc::channel(2);
        let (ready, established) = oneshot::channel();
        let tap = MemoryTap::new();
        let publisher = WebRtcClient::new(config.clone()).with_tap(HandshakeTap {
            events: tap.clone(),
            ready: Some(ready),
            remote_description: None,
        });
        let whip = format!("http://127.0.0.1:{port}/webrtc/v1/whip/live/origin");
        let mut push = Box::pin(publisher.push_with_probe(
            &whip,
            frames,
            Some(commands),
            WhipProbe::default(),
        ));
        let exercise = async {
            established.await.unwrap();
            let id = extract_resource_id_from_tap(&tap);
            let before =
                wait_for_session(port, &id, |r| r["snapshot"]["ice"]["nominated"] == true).await;
            let original = &before["snapshot"]["ice"]["peer_addr"];
            assert!(original.is_string());
            let (mut sink, frames) = frame_channel(32);
            let player = Peer::connect("WHEP", |tap, rx| async move {
                let whep =
                    format!("http://127.0.0.1:{port}/webrtc/v1/whep/live/origin?tracks=audio");
                WebRtcClient::new(config)
                    .with_tap(tap)
                    .pull_into_sink(&whep, &mut sink, Some(rx))
                    .await
            })
            .await;
            let mut audio = frames.filter_map(|item| {
                std::future::ready(match item.frame {
                    MediaFrame::Audio { payload, .. } => Some(payload),
                    _ => None,
                })
            });
            assert_eq!(audio.next().await.unwrap().as_ref(), [0xfc, 0]);
            let start = tap.len();
            control
                .send(WebRtcControl::RebindUdpAndRestart)
                .await
                .unwrap();
            gate.arrived.notified().await;
            // No request can reach the server ICE agent until every marker
            // below is already delivered to a second, independent receiver.
            const LAST_OLD: u8 = 8;
            for i in 1..=LAST_OLD {
                input.send(marker(i)).await.unwrap();
            }
            for i in 1..=LAST_OLD {
                assert_eq!(audio.next().await.unwrap().as_ref(), [0xfc, i]);
            }
            gate.resume.add_permits(1);
            let after = wait_for_session(port, &id, |r| {
                let ice = &r["snapshot"]["ice"];
                ice["restart_count"] == 1
                    && ice["nominated"] == true
                    && ice["peer_addr"].is_string()
                    && &ice["peer_addr"] != original
                    && tap.snapshot()[start..].iter().any(|(_, event)| {
                        matches!(
                            event,
                            TapEvent::Handshake(TapHandshakeEvent::IcePairCheck {
                                nominated: true,
                                ..
                            })
                        )
                    })
            })
            .await;
            input.send(marker(LAST_OLD + 1)).await.unwrap();
            assert_eq!(audio.next().await.unwrap().as_ref(), [0xfc, LAST_OLD + 1]);
            assert_udp_paths(
                &tap,
                TapDir::Tx,
                original.as_str().unwrap(),
                after["snapshot"]["ice"]["peer_addr"].as_str().unwrap(),
                LAST_OLD,
            );
            let report = player.stop().await;
            assert_eq!(report.rtp_sequence_gaps, 0);
        };
        tokio::select! {
            result = &mut push => panic!("WHIP ended during {mode:?} restart: {result:?}"),
            result = time::timeout(Duration::from_secs(10), exercise) => {
                result.unwrap_or_else(|_|panic!("{mode:?} restart did not deliver Opus across both paths"));
            }
        }
        control.send(ClientControl::Stop.into()).await.unwrap();
        let report = time::timeout(Duration::from_secs(5), push)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(report.ice_restarts_started, 1);
        assert_eq!(report.ice_restarts, 1);
        assert_eq!(report.ice_restarts_renominated, 1);
        assert_restart_exchange(
            &tap,
            "whip-offer",
            "whip-answer",
            false,
            mode == IceMode::Lite,
        );
        services.tasks.shutdown().await;
    }
}

#[tokio::test]
async fn full_ice_whep_rebind_drains_the_old_port_and_keeps_opus_contiguous() {
    use super::http::{extract_resource_id_from_tap, wait_for_session};
    use client_utils::http::HttpMethod;
    use ice_formats::IceMode;
    use observability::ObservabilityHub;
    use std::{net::Ipv4Addr, task::Poll};
    use stun_formats::{
        attributes::rfc8445::{IceControlled, UseCandidate},
        message::Message,
        methods::StunMethod,
    };
    use webrtc_client::client::WebRtcControl;
    use webrtc_formats::sdp_extension::rfc8840::TrickleIceSdpFrag;
    use webrtc_server::config::{IceTcp, WebRtcServerConfig};

    let services = services::start_with(
        ObservabilityHub::with_defaults(),
        WebRtcServerConfig {
            ice_mode: IceMode::Full,
            ice_tcp: IceTcp::Disabled,
            ..services::config()
        },
        |http| http,
    )
    .await;
    let port = services.port;
    let config = WebRtcClientConfig {
        bind_address: Ipv4Addr::LOCALHOST.into(),
        transport_policy: IceTransportPolicy::UdpOnly,
        want_video: false,
        trickle_ice: true,
        ..Default::default()
    };
    let marker = |index: u8| make_test_opus_frame(u64::from(index) * 20, &[index]);
    let (input, frames) = mpsc::channel(32);
    input.send(marker(0)).await.unwrap();
    let whip = format!("http://127.0.0.1:{port}/webrtc/v1/whip/live/rebind");
    let publisher = WebRtcClient::new(config.clone());
    let publisher = Peer::connect("WHIP", |tap, rx| async move {
        publisher.with_tap(tap).push(&whip, frames, Some(rx)).await
    })
    .await;
    let whep = format!("http://127.0.0.1:{port}/webrtc/v1/whep/live/rebind?tracks=audio");
    let tap = MemoryTap::new();
    let client = WebRtcClient::new(config).with_tap(tap.clone());
    let (control, commands) = mpsc::channel(2);
    let (mut sink, frames) = frame_channel(32);
    let mut audio = frames.filter_map(|item| {
        std::future::ready(match item.frame {
            MediaFrame::Audio { payload, .. } => Some(payload),
            _ => None,
        })
    });
    let mut pull = Box::pin(client.pull_with_webrtc_control(&whep, &mut sink, Some(commands)));
    const LAST_OLD: u8 = 12;
    let (id, before) = tokio::select! {
        result = &mut pull => panic!("WHEP ended before the first marker: {result:?}"),
        initial = time::timeout(Duration::from_secs(10), async {
            assert_eq!(audio.next().await.unwrap().as_ref(), [0xfc, 0]);
            let id = extract_resource_id_from_tap(&tap);
            let before = wait_for_session(port, &id, |r| r["snapshot"]["ice"]["nominated"] == true).await;
            (id, before)
        }) => initial.expect("initial WHEP nomination and Opus"),
    };
    let old = before["snapshot"]["ice"]["peer_addr"].as_str().unwrap();
    let stun_tx = before["snapshot"]["ice"]["stun_tx"].as_u64().unwrap();
    let (report, ufrag, new) = time::timeout(Duration::from_secs(10), async {
        // Stop polling only the player after it writes the PATCH. The server
        // can check the new port but cannot receive a reply or nomination yet.
        let start = tap.len();
        control
            .send(WebRtcControl::RebindUdpAndRestart)
            .await
            .unwrap();
        std::future::poll_fn(|cx| {
            if let Poll::Ready(result) = pull.as_mut().poll(cx) {
                panic!("WHEP ended before sending the restart: {result:?}");
            }
            if tap.snapshot()[start..].iter().any(|(_, event)| {
                matches!(
                    event,
                    TapEvent::Signaling(TapSignalingEvent::HttpRawHead {
                        direction: TapDir::Tx, raw_head, ..
                    }) if raw_head.starts_with(HttpMethod::Patch.as_str().as_bytes())
                )
            }) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
        let restart = tap.snapshot()[start..]
            .iter()
            .find_map(|(_, event)| match event {
                TapEvent::Signaling(TapSignalingEvent::Sdp {
                    kind: "ice-restart-request",
                    sdp_text,
                    ..
                }) => Some(TrickleIceSdpFrag::parse(sdp_text).unwrap()),
                _ => None,
            })
            .expect("WHEP restart request");
        let new = restart
            .candidates
            .iter()
            .find_map(|c| c.socket_addr())
            .expect("new UDP candidate")
            .to_string();
        assert_ne!(new, old);
        wait_for_session(port, &id, |r| {
            let ice = &r["snapshot"]["ice"];
            ice["restart_count"] == 1 && ice["stun_tx"].as_u64().is_some_and(|n| n > stun_tx)
        })
        .await;
        for i in 1..=LAST_OLD {
            input.send(marker(i)).await.unwrap();
        }
        let queued = wait_for_session(port, &id, |r| {
            r["snapshot"]["media"]["pipeline_latency"]["count"] == LAST_OLD + 1
        })
        .await;
        assert_eq!(queued["snapshot"]["ice"]["peer_addr"], old);

        // Do not assume a receive order between two UDP sockets. Only send
        // the last marker once the server has nominated a different peer.
        tokio::select! {
            result = &mut pull => panic!("WHEP ended during restart: {result:?}"),
            () = async {
                wait_for_session(port, &id, |r| {
                    let ice = &r["snapshot"]["ice"];
                    ice["nominated"] == true && ice["peer_addr"] == new
                }).await;
                input.send(marker(LAST_OLD + 1)).await.unwrap();
                for i in 1..=LAST_OLD + 1 {
                    assert_eq!(audio.next().await.unwrap().as_ref(), [0xfc, i]);
                }
            } => {}
        }
        control.send(ClientControl::Stop.into()).await.unwrap();
        (
            pull.await.unwrap(),
            restart
                .credentials
                .into_effective()
                .ice_ufrag
                .expect("new ICE generation"),
            new,
        )
    })
    .await
    .expect("Full ICE restart did not deliver all Opus markers");
    publisher.stop().await;
    services.tasks.shutdown().await;
    assert_eq!(report.ice_restarts_started, 1);
    assert_eq!(report.ice_restarts, 1);
    assert_eq!(report.ice_restarts_renominated, 1);
    assert_eq!(report.rtp_sequence_gaps, 0);

    let events = tap.snapshot();
    let check = events
        .iter()
        .find_map(|(_, event)| match event {
            TapEvent::Handshake(TapHandshakeEvent::StunTransaction {
                direction: TapDir::Rx,
                raw,
                ..
            }) if webrtc_proto::ice::extract_local_ufrag(raw).as_deref()
                == Some(ufrag.as_str()) =>
            {
                Some(Message::decode(raw).unwrap())
            }
            _ => None,
        })
        .expect("missing Full ICE check on the new port");
    assert_eq!(check.message_method(), StunMethod::BINDING);
    assert!(check.has_attr::<IceControlled>() && !check.has_attr::<UseCandidate>());
    assert_udp_paths(&tap, TapDir::Rx, old, &new, LAST_OLD);
    assert_restart_exchange(&tap, "whep-offer", "whep-answer", true, false);
}

// Compare what each endpoint actually advertised. Do not use the production
// SDP fragment decoder as the oracle for attributes that it might ignore.
fn assert_restart_exchange(tap: &MemoryTap, offer: &str, answer: &str, trickle: bool, lite: bool) {
    use super::http::extract_header;
    use std::collections::BTreeSet;

    let events = tap.snapshot();
    let description = |name: &str| {
        events
            .iter()
            .find_map(|(_, event)| match event {
                TapEvent::Signaling(TapSignalingEvent::Sdp { kind, sdp_text, .. })
                    if *kind == name =>
                {
                    Some(sdp_text.as_ref())
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing {name}"))
    };
    let attributes = |name: &str| {
        description(name)
            .lines()
            .filter(|line| {
                *line == "a=ice-lite"
                    || line.starts_with("a=ice-options:")
                    || line.starts_with("a=ice-pacing:")
            })
            .collect::<BTreeSet<_>>()
    };
    for (initial, restart, is_lite) in [
        (offer, "ice-restart-request", false),
        (answer, "ice-restart-response", lite),
    ] {
        let advertised = attributes(initial);
        assert_eq!(advertised.contains("a=ice-lite"), is_lite, "{initial}");
        assert_eq!(
            advertised.contains("a=ice-options:trickle"),
            trickle,
            "{initial}"
        );
        assert_eq!(attributes(restart), advertised, "{restart}");
        let bundle_tag = description(initial)
            .lines()
            .find_map(|line| line.strip_prefix("a=group:BUNDLE "))
            .and_then(|mids| mids.split_ascii_whitespace().next())
            .expect("BUNDLE tag");
        let mut mids = description(restart)
            .lines()
            .filter_map(|line| line.strip_prefix("a=mid:"));
        assert_eq!(mids.next(), Some(bundle_tag));
        assert!(mids.next().is_none());
        // RFC 8840 §4.4. These endpoints put each credential on the
        // bundled m-section. Check the raw wire scope without logging it.
        for name in [initial, restart] {
            let mut sections = description(name).split("\nm=").peekable();
            // A fragment without session attributes starts directly with m=.
            let session = sections
                .next_if(|part| !part.starts_with("m="))
                .unwrap_or_default();
            let transport = sections
                .find(|m| {
                    m.lines()
                        .any(|line| line.strip_prefix("a=mid:") == Some(bundle_tag))
                })
                .expect("missing BUNDLE transport");
            for prefix in ["a=ice-ufrag:", "a=ice-pwd:"] {
                assert!(
                    !session.lines().any(|line| line.starts_with(prefix)),
                    "{name}"
                );
                let count = transport
                    .lines()
                    .filter(|line| line.starts_with(prefix))
                    .count();
                assert_eq!(count, 1, "{name} {prefix}");
            }
        }
    }
    let mut restart = events.iter().skip_while(|(_, event)| {
        !matches!(
            event,
            TapEvent::Signaling(TapSignalingEvent::Sdp {
                kind: "ice-restart-request",
                ..
            })
        )
    });
    let condition = restart
        .find_map(|(_, event)| match event {
            TapEvent::Signaling(TapSignalingEvent::HttpRawHead {
                direction: TapDir::Tx,
                raw_head,
                ..
            }) if raw_head.starts_with(b"PATCH ") => Some(extract_header(
                &String::from_utf8_lossy(raw_head),
                "if-match",
            )),
            _ => None,
        })
        .expect("restart HTTP request");
    assert!(
        condition.as_deref() == Some("*"),
        "restart must use the wildcard"
    );
}

/// Marker zero is delivered before the restart. Packets sent to different
/// sockets can be read out of order, including across the sequence wrap.
fn assert_udp_paths(tap: &MemoryTap, dir: TapDir, old: &str, new: &str, last_old: u8) {
    use client_utils::tap::{RtpWireTransport, TapTransportKind};
    use std::net::SocketAddr;
    let old: SocketAddr = old.parse().unwrap();
    let new: SocketAddr = new.parse().unwrap();
    assert_ne!(old, new);
    let mut packets = tap
        .snapshot()
        .into_iter()
        .filter_map(|(_, event)| match event {
            TapEvent::TransportUnit {
                direction,
                kind:
                    TapTransportKind::Rtp {
                        ssrc,
                        seq,
                        transport: RtpWireTransport::Udp { local, .. },
                        ..
                    },
                ..
            } if direction == dir => Some((ssrc, seq, local)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(packets.len(), usize::from(last_old) + 2);
    let (ssrc, first, _) = packets[0];
    packets.sort_unstable_by_key(|(_, seq, _)| seq.wrapping_sub(first));
    for (i, packet) in packets.into_iter().enumerate() {
        let port = if i <= usize::from(last_old) { old } else { new };
        assert_eq!(packet, (ssrc, first.wrapping_add(i as u16), port));
    }
}

struct HandshakeTap {
    events: MemoryTap,
    ready: Option<oneshot::Sender<()>>,
    remote_description: Option<oneshot::Sender<()>>,
}

impl WireTap for HandshakeTap {
    const ENABLED: bool = true;

    fn on_event(&mut self, now: Instant, event: TapEvent) {
        if matches!(
            event,
            TapEvent::Signaling(TapSignalingEvent::Sdp {
                direction: TapDir::Rx,
                ..
            })
        ) && let Some(remote) = self.remote_description.take()
        {
            let _ = remote.send(());
        }
        if matches!(
            event,
            TapEvent::Handshake(TapHandshakeEvent::DtlsEstablished { .. })
        ) && let Some(ready) = self.ready.take()
        {
            let _ = ready.send(());
        }
        self.events.on_event(now, event);
    }
}

struct Peer {
    events: MemoryTap,
    control: mpsc::Sender<ClientControl>,
    task: JoinHandle<WebRtcClientResult<webrtc_client::WebRtcSessionReport>>,
}

impl Peer {
    async fn connect<F>(
        role: &str,
        run: impl FnOnce(HandshakeTap, mpsc::Receiver<ClientControl>) -> F,
    ) -> Self
    where
        F: Future<Output = WebRtcClientResult<webrtc_client::WebRtcSessionReport>> + Send + 'static,
    {
        let events = MemoryTap::new();
        let (ready, established) = oneshot::channel();
        let (control, rx) = mpsc::channel(4);
        let tap = HandshakeTap {
            events: events.clone(),
            ready: Some(ready),
            remote_description: None,
        };
        let mut task = tokio::spawn(run(tap, rx));
        tokio::select! {
            result = &mut task => panic!("{role} ended before DTLS: {result:?}"),
            result = established => {
                if result.is_err() {
                    panic!("{role} handshake failed: {:?}", task.await);
                }
            }
            _ = time::sleep(Duration::from_secs(10)) => panic!("{role} DTLS timed out"),
        }
        Self {
            events,
            control,
            task,
        }
    }

    async fn stop(self) -> webrtc_client::WebRtcSessionReport {
        self.control.send(ClientControl::Stop).await.unwrap();
        time::timeout(Duration::from_secs(5), self.task)
            .await
            .expect("peer did not stop")
            .unwrap()
            .unwrap()
    }
}

pub(super) enum Output {
    FuturesSink,
    TokioChannel,
}

pub(super) struct Loopback {
    services: services::Services,
    pub http_port: u16,
    publisher: Peer,
    player: Peer,
    input: mpsc::Sender<MediaFrame>,
    output: BoxStream<'static, MediaFrame>,
}

impl Loopback {
    pub async fn start(
        stream: &str,
        transport_policy: IceTransportPolicy,
        whep_mode: WhepSignalingMode,
        output: Output,
    ) -> Self {
        Self::connect(
            services::start().await,
            stream,
            WebRtcClientConfig {
                transport_policy,
                ..Default::default()
            },
            WebRtcClientConfig {
                whep_mode,
                ..Default::default()
            },
            output,
        )
        .await
    }

    pub(super) async fn connect(
        services: services::Services,
        stream: &str,
        publisher_config: WebRtcClientConfig,
        player_config: WebRtcClientConfig,
        output: Output,
    ) -> Self {
        let http_port = services.port;
        let url = |role| format!("http://127.0.0.1:{http_port}/webrtc/v1/{role}/live/{stream}");
        let whip = url("whip");
        let (input, frames) = mpsc::channel(64);
        input.send(make_test_opus_frame(0, b"SEED")).await.unwrap();
        let publisher = Peer::connect("WHIP", |tap, rx| async move {
            WebRtcClient::new(publisher_config)
                .with_tap(tap)
                .push(&whip, frames, Some(rx))
                .await
        })
        .await;

        // WHIP is registered now. A WHEP 404 is a real failure.
        let whep = url("whep");
        let client = WebRtcClient::new(player_config);
        let (player, output) = match output {
            Output::FuturesSink => {
                let (mut sink, frames) = frame_channel(64);
                let player = Peer::connect("WHEP", |tap, rx| async move {
                    client
                        .with_tap(tap)
                        .pull_into_sink(&whep, &mut sink, Some(rx))
                        .await
                })
                .await;
                (player, frames.map(|item| item.frame).boxed())
            }
            Output::TokioChannel => {
                let (tx, mut frames) = mpsc::channel(64);
                let player = Peer::connect("WHEP", |tap, rx| async move {
                    client.with_tap(tap).pull(&whep, tx, Some(rx)).await
                })
                .await;
                (
                    player,
                    stream::poll_fn(move |cx| frames.poll_recv(cx)).boxed(),
                )
            }
        };
        Self {
            services,
            http_port,
            publisher,
            player,
            input,
            output,
        }
    }

    pub async fn expect_opus(&mut self, payload: &[u8]) {
        let mut ts_ms = 0;
        let mut tick = time::interval(Duration::from_millis(20));
        tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        time::timeout(Duration::from_secs(6), async {
            loop {
                tokio::select! {
                    item = self.output.next() => {
                        if let MediaFrame::Audio { payload: audio, .. } = item.expect("WHEP ended before Opus")
                            && audio.strip_prefix(&[0xfc]) == Some(payload)
                        {
                            return;
                        }
                    }
                    _ = tick.tick() => {
                        ts_ms += 20;
                        self.input.try_send(make_test_opus_frame(ts_ms, payload)).expect("WHIP stopped consuming Opus");
                    }
                }
            }
        }).await.expect("no matching Opus after DTLS");
    }

    pub fn publisher_tap(&self) -> &MemoryTap {
        &self.publisher.events
    }

    pub fn player_tap(&self) -> &MemoryTap {
        &self.player.events
    }

    pub async fn stop(
        self,
    ) -> (
        webrtc_client::WebRtcSessionReport,
        webrtc_client::WebRtcSessionReport,
    ) {
        let player = self.player.stop().await;
        let publisher = self.publisher.stop().await;
        self.services.tasks.shutdown().await;
        (publisher, player)
    }
}
