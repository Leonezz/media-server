use std::{
    net::{IpAddr, Ipv4Addr},
    sync::Arc,
    time::{Duration, Instant},
};

use client_utils::{
    sink::{ClientControl, frame_channel},
    tap::{MemoryTap, TapEvent, TapSignalingEvent},
};
use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{
        AudioCodecCommon, AudioConfig, AudioFormat, AudioFrameInfo, ChannelLayout, OpusConfig,
        SampleFormat, SampleRate,
    },
    video::{VideoCodecCommon, VideoFrameInfo, VideoFrameUnit},
};
use futures::StreamExt;
use http_server::{
    config::{MoqEndpointInfo, ProtocolEndpointInfo, ServerProtocolsInfo},
    server::HttpServer,
};
use moq_client::client::{MoqClient, MoqClientConfig};
use moq_formats::{
    msf::MsfCatalogDocument,
    primitives::{GroupId, Location, ObjectId},
};
use moq_server::{config::MoqServerConfig, server::MoqServer};
use observability::ObservabilityHub;
use stream_center::{
    events::{PublishRequest, SubscribeRequest},
    gop::MediaFrame,
    stream_center::StreamCenter,
    stream_source::{PlayProtocol, PublishProtocol},
};
use stream_types::{EndpointInfo, StreamIdentifier};
use tokio::{
    net::TcpListener,
    sync::mpsc,
    time::{interval, timeout},
};
use tokio_util::bytes::Bytes;

#[path = "common/h264.rs"]
mod h264;
use h264::make_test_video_config;

#[path = "../../servers/utils/tests/support/services.rs"]
mod services_owner;
use services_owner::ServiceTasks;

#[path = "common/http.rs"]
mod http;

async fn http_get_json(port: u16, path: &str) -> serde_json::Value {
    use client_utils::http::{HttpMethod, HttpRequest};
    let (head, body) = http::exchange(port, HttpRequest::new(HttpMethod::Get, path)).await;
    assert_eq!(head.status, 200);
    serde_json::from_str(&body).unwrap()
}

#[test]
fn test_example_config_parses_moq_section() {
    let manifest_dir = env!("CARGO_MANIFEST_DIR");
    let path = format!("{manifest_dir}/../config/config.example.ini");
    let cfg = yam_server::config::AppConfig::load(yam_server::cli::AppCli {
        config: Some(path.into()),
        ..Default::default()
    })
    .unwrap();
    let moq = cfg.moq().unwrap();
    assert_eq!(moq.webtransport_path, "/moq");
    assert_eq!(moq.port, 4443);
}

#[tokio::test]
async fn test_moq_native_quic_and_webtransport_e2e_with_fetch_and_observability() {
    let obs_hub = ObservabilityHub::with_defaults();
    let stream_center = StreamCenter::with_observability(obs_hub.clone());
    let sc_tx = stream_center.handle();
    let mut tasks = ServiceTasks::new(stream_center);

    let moq_srv = MoqServer::new(
        MoqServerConfig {
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            ..Default::default()
        },
        sc_tx.clone(),
        server_utils::auth::AdmissionService::local_development(),
    )
    .with_observability(obs_hub.clone());
    let moq_srv = moq_srv.prepare(tasks.cancellation()).await.unwrap();
    let moq_port = moq_srv.bound_port();
    let cert_hashes_handle = moq_srv.cert_hashes_handle();
    let initial_hashes = cert_hashes_handle.current_sha256_hashes();
    tasks.start(|stop| moq_srv.run_until(stop));

    let http_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let http_port = http_listener.local_addr().unwrap().port();
    let http_srv = HttpServer::try_new(
        http_listener,
        sc_tx.clone(),
        None,
        server_utils::auth::AdmissionService::local_development(),
    )
    .unwrap()
    .with_observability(obs_hub.clone())
    .with_protocols_info(ServerProtocolsInfo {
        version: "0.1.0".to_owned(),
        http: ProtocolEndpointInfo {
            enabled: true,
            port: http_port,
        },
        https: Default::default(),
        http3: Default::default(),
        rtmp: Default::default(),
        rtmps: Default::default(),
        rtsp: Default::default(),
        rtsps: Default::default(),
        webrtc_udp: Default::default(),
        moq: MoqEndpointInfo {
            enabled: true,
            port: moq_port,
            webtransport_path: "/moq".to_owned(),
            cert_sha256_hashes: initial_hashes,
        },
        srt: Default::default(),
        rist: Default::default(),
        gb28181: Default::default(),
        monitoring: None,
    })
    .with_moq_cert_hashes_getter(Arc::new(move || cert_hashes_handle.current_sha256_hashes()));
    tasks.start(|stop| http_srv.run_until(stop));

    // 1. Verify `/rest/v1/server-info` exposes dynamic self-signed ECDSA P-256 SHA-256 cert fingerprint
    let info = http_get_json(http_port, "/rest/v1/server-info").await;
    assert_eq!(info["moq"]["enabled"], true);
    assert_eq!(info["moq"]["port"], moq_port);
    let cert_hash = info["moq"]["cert_sha256_hashes"][0]
        .as_str()
        .expect("cert hash present")
        .to_owned();
    assert_eq!(cert_hash.len(), 64);

    let raw_quic_url = format!("moqt://127.0.0.1:{moq_port}/moq/live/moq_e2e");
    let wt_url = format!("https://127.0.0.1:{moq_port}/moq/live/moq_e2e");

    // 2. Connect Native QUIC (`ALPN: moqt`) Publisher via `MoqClient`
    let pub_client = MoqClient::new(
        MoqClientConfig::default().with_pinned_sha256_hashes(vec![cert_hash.clone()]),
    );
    let (pub_tx, pub_rx) = mpsc::channel(64);
    let (pub_ctrl_tx, pub_ctrl_rx) = mpsc::channel(8);
    let push_url = raw_quic_url.clone();
    let push_task =
        tokio::spawn(async move { pub_client.push(&push_url, pub_rx, Some(pub_ctrl_rx)).await });

    let (sps_nal, pps_nal, idr_nal, p_nal, vcfg) = make_test_video_config();
    let afmt = AudioFormat {
        sample_rate: SampleRate::Hz48000,
        sample_format: SampleFormat::S16,
        channels: ChannelLayout::Stereo,
    };

    pub_tx
        .send(MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(vcfg),
            layer_id: None,
        })
        .await
        .unwrap();
    pub_tx
        .send(MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: afmt,
            config: Box::new(AudioConfig::Opus(OpusConfig::default())),
        })
        .await
        .unwrap();

    // GOP 0 + GOP 1 frames
    for (ts_ms, is_key) in [(0u64, true), (33, false), (66, true)] {
        let nals = if is_key {
            vec![sps_nal.clone(), pps_nal.clone(), idr_nal.clone()]
        } else {
            vec![p_nal.clone()]
        };
        pub_tx
            .send(MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    if is_key {
                        FrameType::KeyFrame
                    } else {
                        FrameType::CodedFrames
                    },
                    MediaFrameTimestamp::with_timestamp_ms(ts_ms),
                ),
                payload: VideoFrameUnit::H264 { nal_units: nals },
            })
            .await
            .unwrap();
        pub_tx
            .send(MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::OPUS,
                    FrameType::CodedFrames,
                    SampleRate::Hz48000,
                    SampleFormat::S16,
                    ChannelLayout::Stereo,
                    ts_ms * 1_000_000,
                ),
                payload: Bytes::from_static(&[0xf8, 0xff, 0xfe]),
            })
            .await
            .unwrap();
    }

    // Wait briefly for publisher ingest registration, then attach cross-protocol HTTP-FLV StreamCenter subscriber
    let mut flv_sub = {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Ok(sub) = sc_tx
                .subscribe({
                    let mut request = SubscribeRequest::current(
                        PlayProtocol::HTTPFLV,
                        StreamIdentifier::new("live".to_owned(), "moq_e2e".to_owned()).unwrap(),
                        Default::default(),
                    );
                    request.endpoint = EndpointInfo::new(Some("flv-bridge-check".to_owned()), None);
                    request
                })
                .await
            {
                break sub;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for MoQ stream registration in StreamCenter"
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    };

    // 3. Connect WebTransport over HTTP/3 (`ALPN: h3`) Subscriber via `MoqClient` with `MemoryTap`
    let sub_tap = MemoryTap::new();
    let sub_client = MoqClient::new(
        MoqClientConfig::default().with_pinned_sha256_hashes(vec![cert_hash.clone()]),
    )
    .with_tap(sub_tap.clone());
    let (sink, mut wt_rx) = frame_channel(64);
    let (sub_ctrl_tx, sub_ctrl_rx) = mpsc::channel(8);
    let pull_url = wt_url.clone();
    let pull_task = tokio::spawn(async move {
        sub_client
            .pull_into_sink(&pull_url, sink, Some(sub_ctrl_rx))
            .await
    });

    let mut flv_got_vcfg = false;
    let mut flv_got_video = 0usize;
    let mut flv_got_audio = 0usize;
    let mut wt_got_vcfg = false;
    let mut wt_got_video = 0usize;
    let mut wt_got_audio = 0usize;

    let mut ts_ms = 100u64;
    let mut tick = interval(Duration::from_millis(25));
    let deadline = Instant::now() + Duration::from_secs(5);

    while Instant::now() < deadline
        && (!flv_got_vcfg
            || flv_got_video < 2
            || flv_got_audio < 1
            || !wt_got_vcfg
            || wt_got_video < 1
            || wt_got_audio < 1)
    {
        tokio::select! {
            maybe_wt = wt_rx.next() => {
                if let Some(item) = maybe_wt {
                    match item.frame {
                        MediaFrame::VideoConfig { .. } => wt_got_vcfg = true,
                        MediaFrame::Video { .. } => wt_got_video += 1,
                        MediaFrame::Audio { .. } => wt_got_audio += 1,
                        _ => {}
                    }
                }
            }
            _ = tick.tick() => {
                let _ = pub_tx.try_send(MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::AVC,
                        FrameType::KeyFrame,
                        MediaFrameTimestamp::with_timestamp_ms(ts_ms),
                    ),
                    payload: VideoFrameUnit::H264 {
                        nal_units: vec![sps_nal.clone(), pps_nal.clone(), idr_nal.clone()],
                    },
                });
                let _ = pub_tx.try_send(MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        AudioCodecCommon::OPUS,
                        FrameType::CodedFrames,
                        SampleRate::Hz48000,
                        SampleFormat::S16,
                        ChannelLayout::Stereo,
                        ts_ms * 1_000_000,
                    ),
                    payload: Bytes::from_static(&[0xf8, 0xff, 0xfe]),
                });
                ts_ms += 33;

                while let Ok(Some(f)) = flv_sub.try_recv() {
                    match f {
                        MediaFrame::VideoConfig { .. } => flv_got_vcfg = true,
                        MediaFrame::Video { .. } => flv_got_video += 1,
                        MediaFrame::Audio { .. } => flv_got_audio += 1,
                        _ => {}
                    }
                }
            }
        }
    }

    assert!(flv_got_vcfg && flv_got_video >= 2 && flv_got_audio >= 1);
    assert!(wt_got_vcfg && wt_got_video >= 1 && wt_got_audio >= 1);

    // Verify decoded MSF Catalog snapshot captured by subscriber's `MemoryTap` contains `avc1.*` + `initData`
    let tap_events = sub_tap.snapshot();
    let found_catalog = tap_events.iter().any(|(_, ev)| match ev {
        TapEvent::Signaling(TapSignalingEvent::MsfCatalog { raw_json, .. }) => matches!(
            MsfCatalogDocument::from_json_slice(raw_json),
            Ok(MsfCatalogDocument::Snapshot(cat))
                if cat.tracks.iter().any(|t| t.name == "video" && t.init_data.is_some())
        ),
        _ => false,
    });
    assert!(
        found_catalog,
        "WebTransport subscriber did not receive valid MSF Catalog snapshot"
    );

    // 4. Verify Observability REST endpoint reports both `raw_quic` publisher & `webtransport` subscriber `moq_session` nodes!
    let sessions_json = http_get_json(http_port, "/rest/v1/sessions?kind=moq_session").await;
    let items = sessions_json.as_array().expect("sessions array");
    assert!(
        items.len() >= 2,
        "expected >=2 active moq_session observability nodes, got {items:?}"
    );
    assert!(items.iter().any(|n| {
        n["snapshot"]["role"] == "publish"
            && n["snapshot"]["transport"]["underlay"] == "raw_quic"
            && n["snapshot"]["stream_id"] == "live/moq_e2e"
    }));
    assert!(items.iter().any(|n| {
        n["snapshot"]["role"] == "play"
            && n["snapshot"]["transport"]["underlay"] == "webtransport"
            && n["snapshot"]["stream_id"] == "live/moq_e2e"
    }));

    // 5. Issue standalone `MoqClient::fetch` over WebTransport for video Group 0..=5 while publisher ticks
    let pump_tx = pub_tx.clone();
    let pump_sps = sps_nal.clone();
    let pump_pps = pps_nal.clone();
    let pump_idr = idr_nal.clone();
    let pump_task = tokio::spawn(async move {
        let mut tick = interval(Duration::from_millis(20));
        loop {
            tick.tick().await;
            if pump_tx
                .send(MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::AVC,
                        FrameType::KeyFrame,
                        MediaFrameTimestamp::with_timestamp_ms(ts_ms),
                    ),
                    payload: VideoFrameUnit::H264 {
                        nal_units: vec![pump_sps.clone(), pump_pps.clone(), pump_idr.clone()],
                    },
                })
                .await
                .is_err()
            {
                break;
            }
            if pump_tx
                .send(MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        AudioCodecCommon::OPUS,
                        FrameType::CodedFrames,
                        SampleRate::Hz48000,
                        SampleFormat::S16,
                        ChannelLayout::Stereo,
                        ts_ms * 1_000_000,
                    ),
                    payload: Bytes::from_static(&[0xf8, 0xff, 0xfe]),
                })
                .await
                .is_err()
            {
                break;
            }
            ts_ms += 33;
        }
    });

    let fetch_client =
        MoqClient::new(MoqClientConfig::default().with_pinned_sha256_hashes(vec![cert_hash]));
    let fetch_batch = timeout(
        Duration::from_secs(4),
        fetch_client.fetch(
            &wt_url,
            "video",
            Location {
                group: GroupId(0),
                object: ObjectId(0),
            },
            Location {
                group: GroupId(10),
                object: ObjectId(10),
            },
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        !fetch_batch.objects.is_empty() && fetch_batch.decode_result.is_ok(),
        "expected standalone WebTransport FETCH to retrieve cached video objects"
    );

    pump_task.abort();
    if let Err(error) = pump_task.await {
        assert!(error.is_cancelled());
    }
    sub_ctrl_tx.send(ClientControl::Stop).await.unwrap();
    timeout(Duration::from_secs(3), pull_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    pub_ctrl_tx.send(ClientControl::Stop).await.unwrap();
    drop(pub_tx);
    timeout(Duration::from_secs(3), push_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    tasks.shutdown().await;
}

#[tokio::test]
async fn test_rtmp_ingest_to_moq_egress_cross_protocol_bridge() {
    run_rtmp_to_moq_bridge(BridgeExit::SubscriberStop).await;
}

#[tokio::test]
async fn moq_subscriber_drains_clean_upstream_eof_without_a_local_stop() {
    run_rtmp_to_moq_bridge(BridgeExit::UpstreamClose).await;
}

enum BridgeExit {
    SubscriberStop,
    UpstreamClose,
}

async fn run_rtmp_to_moq_bridge(exit: BridgeExit) {
    let stream_center = StreamCenter::new();
    let sc_tx = stream_center.handle();
    let mut tasks = ServiceTasks::new(stream_center);

    let moq_srv = MoqServer::new(
        MoqServerConfig {
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            ..Default::default()
        },
        sc_tx.clone(),
        server_utils::auth::AdmissionService::local_development(),
    );
    let moq_srv = moq_srv.prepare(tasks.cancellation()).await.unwrap();
    let moq_port = moq_srv.bound_port();
    let cert_hash = moq_srv.cert_hashes_handle().current_sha256_hashes()[0].clone();
    tasks.start(|stop| moq_srv.run_until(stop));

    // 1. Publish into StreamCenter simulating an RTMP upstream source
    let stream_id = StreamIdentifier::new("live".to_owned(), "rtmp_src".to_owned()).unwrap();
    let pub_resp = sc_tx
        .publish(PublishRequest {
            protocol: PublishProtocol::RTMP,
            stream_id,
            endpoint: EndpointInfo::new(Some("rtmp-pub-1".to_owned()), None),
            attributes: Default::default(),
            track_ids: Default::default(),
        })
        .await
        .unwrap();

    let (sps_nal, pps_nal, idr_nal, p_nal, vcfg) = make_test_video_config();
    let acfg = AudioConfig::Opus(OpusConfig::default());
    let afmt = AudioFormat {
        sample_rate: SampleRate::Hz48000,
        sample_format: SampleFormat::S16,
        channels: ChannelLayout::Stereo,
    };

    pub_resp
        .send(MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(vcfg),
            layer_id: None,
        })
        .await
        .unwrap();
    pub_resp
        .send(MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: afmt,
            config: Box::new(acfg),
        })
        .await
        .unwrap();
    pub_resp
        .send(MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_nano(0),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![sps_nal.clone(), pps_nal.clone(), idr_nal.clone()],
            },
        })
        .await
        .unwrap();
    pub_resp
        .send(MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                20_000_000,
            ),
            payload: Bytes::from_static(&[0xf8, 0xff, 0xfe]),
        })
        .await
        .unwrap();

    timeout(Duration::from_secs(4), async {
        loop {
            let desc = sc_tx.describe(&pub_resp.key().stream_id).await.unwrap();
            if desc.video_config.is_some() && desc.audio_config.is_some() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("bridge must advertise both tracks before we subscribe");

    // 2. Connect MoQ subscriber via `MoqClient` and verify GOP fast-start + synthesized MSF catalog + live A/V delivery
    let url = format!("moqt://127.0.0.1:{moq_port}/moq/live/rtmp_src");
    let sub_client =
        MoqClient::new(MoqClientConfig::default().with_pinned_sha256_hashes(vec![cert_hash]));
    let (sink, mut sub_rx) = frame_channel(64);
    let (sub_ctrl_tx, sub_ctrl_rx) = mpsc::channel(8);
    let pull_task = tokio::spawn(async move {
        sub_client
            .pull_into_sink(&url, sink, Some(sub_ctrl_rx))
            .await
    });

    let mut got_vcfg = false;
    let mut got_acfg = false;
    let mut got_video = false;
    let mut got_audio = false;
    let mut ts_ms = 33u64;
    let mut tick = interval(Duration::from_millis(25));
    let deadline = Instant::now() + Duration::from_secs(4);

    while Instant::now() < deadline && (!got_vcfg || !got_acfg || !got_video || !got_audio) {
        tokio::select! {
            maybe_item = sub_rx.next() => {
                let Some(item) = maybe_item else { break; };
                match item.frame {
                    MediaFrame::VideoConfig { .. } => got_vcfg = true,
                    MediaFrame::AudioConfig { .. } => got_acfg = true,
                    MediaFrame::Video { .. } => got_video = true,
                    MediaFrame::Audio { .. } => got_audio = true,
                    MediaFrame::Metadata { .. } => {}
                }
            }
            _ = tick.tick() => {
                let _ = pub_resp.try_send(MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::AVC,
                        FrameType::CodedFrames,
                        MediaFrameTimestamp::with_timestamp_ms(ts_ms),
                    ),
                    payload: VideoFrameUnit::H264 {
                        nal_units: vec![p_nal.clone()],
                    },
                });
                let _ = pub_resp.try_send(MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        AudioCodecCommon::OPUS,
                        FrameType::CodedFrames,
                        SampleRate::Hz48000,
                        SampleFormat::S16,
                        ChannelLayout::Stereo,
                        ts_ms * 1_000_000,
                    ),
                    payload: Bytes::from_static(&[0xf8, 0xff, 0xfe]),
                });
                ts_ms += 33;
            }
        }
    }

    assert!(got_vcfg && got_acfg && got_video && got_audio);
    let pull_result = async {
        timeout(Duration::from_secs(3), pull_task)
            .await
            .expect("subscriber did not exit")
            .expect("subscriber panicked")
    };
    // Closing the upstream also closes QUIC. Observe one cause of exit at a time.
    match exit {
        BridgeExit::SubscriberStop => {
            sub_ctrl_tx.send(ClientControl::Stop).await.unwrap();
            pull_result.await.unwrap();
            pub_resp.close().await.unwrap();
        }
        BridgeExit::UpstreamClose => {
            // Leave more than one congestion window outstanding at EOF. A
            // CONNECTION_CLOSE must not overtake the final media objects.
            for index in 0..24 {
                let mut packet = vec![0xf8; 960];
                packet[1] = index;
                pub_resp
                    .send(MediaFrame::Audio {
                        frame_info: AudioFrameInfo::new(
                            AudioCodecCommon::OPUS,
                            FrameType::CodedFrames,
                            SampleRate::Hz48000,
                            SampleFormat::S16,
                            ChannelLayout::Stereo,
                            (ts_ms + u64::from(index) * 20) * 1_000_000,
                        ),
                        payload: packet.into(),
                    })
                    .await
                    .unwrap();
            }
            pub_resp.close().await.unwrap();
            pull_result
                .await
                .expect("clean upstream EOF must drain successfully");
            let mut tail = Vec::new();
            while let Some(item) = sub_rx.next().await {
                if let MediaFrame::Audio { payload, .. } = item.frame
                    && payload.len() == 960
                {
                    tail.push(payload[1]);
                }
            }
            assert_eq!(tail, (0..24).collect::<Vec<_>>());
        }
    }
    tasks.shutdown().await;
}

#[tokio::test]
async fn test_moq_short_one_gop_publish_namespace_delivers_second_rtt_media_e2e() {
    use client_utils::tap::{TapDir, TapTransportKind};

    let stream_center = StreamCenter::new();
    let sc_tx = stream_center.handle();
    let mut tasks = ServiceTasks::new(stream_center);

    let moq_srv = MoqServer::new(
        MoqServerConfig {
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            ..Default::default()
        },
        sc_tx.clone(),
        server_utils::auth::AdmissionService::local_development(),
    );
    let moq_srv = moq_srv.prepare(tasks.cancellation()).await.unwrap();
    let moq_port = moq_srv.bound_port();
    let cert_hash = moq_srv.cert_hashes_handle().current_sha256_hashes()[0].clone();
    tasks.start(|stop| moq_srv.run_until(stop));

    let url = format!("moqt://127.0.0.1:{moq_port}/moq/live/short_announce");
    let pub_tap = MemoryTap::new();
    let pub_client = MoqClient::new(
        MoqClientConfig {
            publish_mode: moq_client::engine::MoqPublishMode::PublishNamespace,
            ..MoqClientConfig::default()
        }
        .with_pinned_sha256_hashes(vec![cert_hash.clone()]),
    )
    .with_tap(pub_tap.clone());
    let (pub_tx, pub_rx) = mpsc::channel(16);

    let (sps_nal, pps_nal, idr_nal, _p_nal, vcfg) = make_test_video_config();
    let afmt = AudioFormat {
        sample_rate: SampleRate::Hz48000,
        sample_format: SampleFormat::S16,
        channels: ChannelLayout::Stereo,
    };
    pub_tx
        .send(MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(vcfg),
            layer_id: None,
        })
        .await
        .unwrap();
    pub_tx
        .send(MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: afmt,
            config: Box::new(AudioConfig::Opus(OpusConfig::default())),
        })
        .await
        .unwrap();
    pub_tx
        .send(MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_ms(0),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![sps_nal, pps_nal, idr_nal],
            },
        })
        .await
        .unwrap();
    pub_tx
        .send(MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                20_000_000,
            ),
            payload: Bytes::from_static(&[0xf8, 0xff, 0xfe]),
        })
        .await
        .unwrap();
    // Close input channel BEFORE push even starts so PublishNamespace drains a 1-GOP
    // pre-closed input across RTT 1 ("catalog") and RTT 2 ("video" + "audio")!
    drop(pub_tx);

    timeout(Duration::from_secs(4), pub_client.push(&url, pub_rx, None))
        .await
        .expect("short PublishNamespace push timed out")
        .expect("short PublishNamespace push must complete cleanly after 2nd-RTT media ACKs");

    let events = pub_tap.snapshot();
    let rx_subscribes = events
        .iter()
        .filter(|(_, ev)| {
            matches!(
                ev,
                TapEvent::Signaling(TapSignalingEvent::MoqtControl {
                    direction: TapDir::Rx,
                    msg_kind: "SUBSCRIBE",
                    ..
                })
            )
        })
        .count();
    let tx_objects = events
        .iter()
        .filter(|(_, ev)| {
            matches!(
                ev,
                TapEvent::TransportUnit {
                    direction: TapDir::Tx,
                    kind: TapTransportKind::MoqObject { .. },
                    ..
                }
            )
        })
        .count();
    assert_eq!(
        rx_subscribes, 3,
        "server must subscribe to catalog, video, and audio across 2 RTTs"
    );
    assert_eq!(
        tx_objects, 3,
        "publisher must transmit and confirm FINs for catalog, video, and audio"
    );

    // Pulling a missing/unnegotiated stream must fail rather than treating an early close as Ok(()).
    let missing_url = format!("moqt://127.0.0.1:{moq_port}/moq/live/missing_stream");
    let sub_client =
        MoqClient::new(MoqClientConfig::default().with_pinned_sha256_hashes(vec![cert_hash]));
    let (sink, _sub_rx) = frame_channel(16);
    let pull_res = timeout(
        Duration::from_secs(3),
        sub_client.pull_into_sink(&missing_url, sink, None),
    )
    .await
    .expect("missing stream pull timed out");
    assert!(
        pull_res.is_err(),
        "unnegotiated pull must not return Ok(())"
    );

    tasks.shutdown().await;
}
