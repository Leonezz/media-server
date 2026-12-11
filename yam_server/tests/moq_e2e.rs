use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr},
    sync::Arc,
    time::{Duration, Instant},
};

use client_utils::{
    sink::{ClientControl, FuturesMpscMediaSink},
    tap::{MemoryTap, TapEvent, TapSignalingEvent},
};
use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{
        AudioCodecCommon, AudioConfig, AudioFormat, AudioFrameInfo, ChannelLayout, OpusConfig,
        SampleFormat, SampleRate,
    },
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
};
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
    nalu::NalUnit,
    pps::Pps,
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
};
use futures::StreamExt;
use http_server::{
    config::{HttpServerConfig, MoqEndpointInfo, ProtocolEndpointInfo, ServerProtocolsInfo},
    server::HttpServer,
};
use moq_client::client::{MoqClient, MoqClientConfig};
use moq_formats::{
    msf::MsfCatalogDocument,
    primitives::{GroupId, Location, ObjectId},
};
use moq_server::{config::MoqServerConfig, server::MoqServer};
use observability::ObservabilityHub;
use server_utils::service_bus::ServiceBus;
use stream_center::{
    events::{EndpointInfo, StreamCenterEvent, StreamTrackIds},
    gop::MediaFrame,
    stream_center::StreamCenter,
    stream_source::{PlayProtocol, PublishProtocol, StreamIdentifier},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{mpsc, oneshot},
    time::{interval, timeout},
};
use tokio_util::bytes::Bytes;
use wire_codec::WireDecode;

const TEST_SPS_NALU: &[u8] = &[
    0x67, 0x42, 0xc0, 0x1e, 0xd9, 0x01, 0x01, 0xfb, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10, 0x00,
    0x00, 0x03, 0x03, 0xc0, 0xf1, 0x42, 0x99, 0x60,
];
const TEST_PPS_NALU: &[u8] = &[0x68, 0xcb, 0x83, 0xcb, 0x20];
const TEST_IDR_NALU: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x10];
const TEST_NON_IDR_NALU: &[u8] = &[0x41, 0x9a, 0x24, 0x6c];

fn make_test_video_config() -> (NalUnit, NalUnit, NalUnit, NalUnit, VideoConfig) {
    let sps_nalu = NalUnit::decode_from_bytes(Bytes::from_static(TEST_SPS_NALU)).unwrap();
    let pps_nalu = NalUnit::decode_from_bytes(Bytes::from_static(TEST_PPS_NALU)).unwrap();
    let idr_nalu = NalUnit::decode_from_bytes(Bytes::from_static(TEST_IDR_NALU)).unwrap();
    let p_nalu = NalUnit::decode_from_bytes(Bytes::from_static(TEST_NON_IDR_NALU)).unwrap();
    let sps = Sps::try_from(&sps_nalu).unwrap();
    let pps = Pps::try_from((ChromaFormatIdc::Chroma420, &pps_nalu)).unwrap();
    let vcfg = VideoConfig::from(AvcDecoderConfigurationRecord::from((&sps, &pps)));
    (sps_nalu, pps_nalu, idr_nalu, p_nalu, vcfg)
}

async fn http_get_json(port: u16, path: &str) -> serde_json::Value {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut resp = Vec::new();
    stream.read_to_end(&mut resp).await.unwrap();
    let resp_str = String::from_utf8(resp).unwrap();
    let (head, body) = resp_str.split_once("\r\n\r\n").unwrap();
    assert!(
        head.starts_with("HTTP/1.1 200"),
        "unexpected HTTP head: {head}"
    );
    serde_json::from_str(body).unwrap()
}

#[test]
fn test_example_config_parses_moq_section() {
    let manifest_dir = env!("CARGO_MANIFEST_DIR");
    let path = format!("{manifest_dir}/../config/config.example.ini");
    let cfg = yam_server::config::AppConfig::new(Some(path)).unwrap();
    cfg.validate().unwrap();
    let dbg = format!("{cfg:?}");
    assert!(dbg.contains("webtransport_path: \"/moq\""));
    assert!(dbg.contains("port: 4443"));
}

#[tokio::test]
async fn test_moq_native_quic_and_webtransport_e2e_with_fetch_and_observability() {
    let (obs_hub, _obs_layer) = ObservabilityHub::with_defaults();
    let mut stream_center = StreamCenter::with_observability(obs_hub.clone());
    let sc_tx = stream_center.get_event_sender();
    tokio::spawn(async move {
        let _ = stream_center.run().await;
    });

    let mut moq_srv = MoqServer::new(
        MoqServerConfig {
            enable: true,
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            ..Default::default()
        },
        sc_tx.clone(),
    )
    .unwrap()
    .with_observability(obs_hub.clone());
    let moq_port = moq_srv.bind().unwrap();
    let cert_hashes_handle = moq_srv.cert_hashes_handle();
    let initial_hashes = cert_hashes_handle.current_sha256_hashes();
    tokio::spawn(async move {
        let _ = moq_srv.run().await;
    });

    let http_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let http_port = http_listener.local_addr().unwrap().port();
    let http_srv = HttpServer::new(
        HttpServerConfig {
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: http_port,
            workers: 1,
        },
        sc_tx.clone(),
        ServiceBus::new(),
    )
    .with_observability(obs_hub.clone())
    .with_protocols_info(ServerProtocolsInfo {
        version: "0.1.0".to_owned(),
        http: ProtocolEndpointInfo {
            enabled: true,
            port: http_port,
        },
        rtmp: Default::default(),
        rtsp: Default::default(),
        webrtc_udp: Default::default(),
        moq: MoqEndpointInfo {
            enabled: true,
            port: moq_port,
            webtransport_path: "/moq".to_owned(),
            cert_sha256_hashes: initial_hashes,
        },
        monitoring: None,
    })
    .with_moq_cert_hashes_getter(Arc::new(move || cert_hashes_handle.current_sha256_hashes()));
    tokio::spawn(async move {
        let _ = http_srv.with_listener(http_listener).run().await;
    });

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
                payload: Bytes::from_static(b"opus-frame-moq"),
            })
            .await
            .unwrap();
    }

    // Wait briefly for publisher ingest registration, then attach cross-protocol HTTP-FLV StreamCenter subscriber
    let mut flv_sub = {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let (flv_tx, flv_rx) = oneshot::channel();
            sc_tx
                .send(StreamCenterEvent::Subscribe {
                    stream_id: StreamIdentifier {
                        app: "live".to_owned(),
                        stream_name: "moq_e2e".to_owned(),
                    },
                    protocol: PlayProtocol::HTTPFLV,
                    endpoint: EndpointInfo::new(Some("flv-bridge-check".to_owned()), None),
                    context: HashMap::from([("backtraceGopCnt".to_owned(), "1".to_owned())]),
                    result_sender: flv_tx,
                })
                .unwrap();
            if let Ok(Ok(sub)) = flv_rx.await {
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
    let (sink, mut wt_rx) = FuturesMpscMediaSink::channel(64);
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
                    payload: Bytes::from_static(b"opus-live-tick"),
                });
                ts_ms += 33;

                while let Ok(f) = flv_sub.media_receiver.try_recv() {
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
                    payload: Bytes::from_static(b"opus-fetch-tick"),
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
        !fetch_batch.objects.is_empty(),
        "expected standalone WebTransport FETCH to retrieve cached video objects"
    );

    pump_task.abort();
    let _ = sub_ctrl_tx.send(ClientControl::Stop).await;
    let _ = pub_ctrl_tx.send(ClientControl::Stop).await;
    drop(pub_tx);
    timeout(Duration::from_secs(3), pull_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    timeout(Duration::from_secs(3), push_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn test_rtmp_ingest_to_moq_egress_cross_protocol_bridge() {
    let mut stream_center = StreamCenter::new();
    let sc_tx = stream_center.get_event_sender();
    tokio::spawn(async move {
        let _ = stream_center.run().await;
    });

    let mut moq_srv = MoqServer::new(
        MoqServerConfig {
            enable: true,
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            ..Default::default()
        },
        sc_tx.clone(),
    )
    .unwrap();
    let moq_port = moq_srv.bind().unwrap();
    let cert_hash = moq_srv.cert_hashes_handle().current_sha256_hashes()[0].clone();
    tokio::spawn(async move {
        let _ = moq_srv.run().await;
    });

    // 1. Publish into StreamCenter simulating an RTMP upstream source
    let stream_id = StreamIdentifier {
        app: "live".to_owned(),
        stream_name: "rtmp_src".to_owned(),
    };
    let (pub_tx, pub_rx) = oneshot::channel();
    sc_tx
        .send(StreamCenterEvent::Publish {
            protocol: PublishProtocol::RTMP,
            stream_id,
            endpoint: EndpointInfo::new(Some("rtmp-pub-1".to_owned()), None),
            track_ids: Box::new(StreamTrackIds::default()),
            context: HashMap::new(),
            result_sender: pub_tx,
        })
        .unwrap();
    let pub_resp = pub_rx.await.unwrap().unwrap();

    let (sps_nal, pps_nal, idr_nal, p_nal, vcfg) = make_test_video_config();
    let acfg = AudioConfig::Opus(OpusConfig::default());
    let afmt = AudioFormat {
        sample_rate: SampleRate::Hz48000,
        sample_format: SampleFormat::S16,
        channels: ChannelLayout::Stereo,
    };

    pub_resp
        .frame_sender
        .send(MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(vcfg),
            layer_id: None,
        })
        .await
        .unwrap();
    pub_resp
        .frame_sender
        .send(MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: afmt,
            config: Box::new(acfg),
        })
        .await
        .unwrap();
    pub_resp
        .frame_sender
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
        .frame_sender
        .send(MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                20_000_000,
            ),
            payload: Bytes::from_static(b"rtmp-bridged-audio-0"),
        })
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(25)).await;

    // 2. Connect MoQ subscriber via `MoqClient` and verify GOP fast-start + synthesized MSF catalog + live A/V delivery
    let url = format!("moqt://127.0.0.1:{moq_port}/moq/live/rtmp_src");
    let sub_client =
        MoqClient::new(MoqClientConfig::default().with_pinned_sha256_hashes(vec![cert_hash]));
    let (sink, mut sub_rx) = FuturesMpscMediaSink::channel(64);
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
                let _ = pub_resp.frame_sender.try_send(MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::AVC,
                        FrameType::CodedFrames,
                        MediaFrameTimestamp::with_timestamp_ms(ts_ms),
                    ),
                    payload: VideoFrameUnit::H264 {
                        nal_units: vec![p_nal.clone()],
                    },
                });
                let _ = pub_resp.frame_sender.try_send(MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        AudioCodecCommon::OPUS,
                        FrameType::CodedFrames,
                        SampleRate::Hz48000,
                        SampleFormat::S16,
                        ChannelLayout::Stereo,
                        ts_ms * 1_000_000,
                    ),
                    payload: Bytes::from_static(b"rtmp-bridged-audio-live"),
                });
                ts_ms += 33;
            }
        }
    }

    assert!(got_vcfg && got_acfg && got_video && got_audio);
    let _ = sub_ctrl_tx.send(ClientControl::Stop).await;
    timeout(Duration::from_secs(3), pull_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
