use std::{
    net::{IpAddr, Ipv4Addr},
    sync::Arc,
    time::{Duration, Instant},
};

use client_utils::{
    sink::{ClientControl, frame_channel},
    tap::{MemoryTap, TapDir, TapEvent, TapMoqDelivery, TapSignalingEvent, TapTransportKind},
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
use moq_client::{
    client::{MoqClient, MoqClientConfig},
    url::MoqTargetUrl,
};
use moq_formats::{
    loc::{LocHeaderView, LocObjectProperties},
    msf::MsfCatalogDocument,
    primitives::{FullTrackName, GroupId, Location, ObjectId},
    transport::{
        data_streams::FetchObjectRecord,
        params::{GroupOrder, LocationFilter},
    },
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
    net::{TcpListener, UdpSocket},
    sync::mpsc,
    time::{interval, timeout},
};
use tokio_util::bytes::Bytes;
use wire_codec::WireDecode;

#[path = "common/h264.rs"]
mod h264;
use h264::make_test_video_config;

#[path = "../../servers/utils/tests/support/services.rs"]
mod services_owner;
use services_owner::ServiceTasks;

#[path = "common/http.rs"]
mod http;

#[path = "moq_e2e/imquic.rs"]
mod imquic;

/// IMQUIC_EXAMPLES=/path/to/imquic/examples cargo test -p yam_server --test moq_e2e \
///     imquic_native_quic -- --ignored --nocapture
#[tokio::test]
#[ignore = "requires imquic 134ccba examples, FFmpeg (libx264 and libopus) and ffprobe"]
async fn imquic_native_quic() {
    timeout(Duration::from_secs(75), imquic::run())
        .await
        .expect("imquic interop deadline");
}

// Catalog payloads are redacted by the tap. Keep the exact media bytes and LOC
// property bytes, independently of the aliases chosen on each connection.
fn tapped_media(tap: &MemoryTap) -> Vec<(Location, Bytes, Bytes)> {
    tap.snapshot()
        .into_iter()
        .filter_map(|(_, event)| match event {
            TapEvent::TransportUnit {
                kind:
                    TapTransportKind::MoqObject {
                        group_id,
                        object_id,
                        loc_header,
                        ..
                    },
                payload,
                ..
            } if !payload.is_empty() => Some((
                Location {
                    group: GroupId(group_id),
                    object: ObjectId(object_id),
                },
                loc_header,
                payload,
            )),
            _ => None,
        })
        .collect()
}

enum VideoFetch {
    // The last requested object is not known to end the group.
    OpenPrefix(usize),
    ClosedGroup,
    LiveEdge,
}

fn assert_fetch_exchange(
    tap: &MemoryTap,
    track: &FullTrackName,
    start: Location,
    end: Location,
    case: &VideoFetch,
) {
    use moq_formats::transport::messages::RequestStreamMessage as Message;
    let events = tap.snapshot();
    let controls: Vec<_> = events
        .iter()
        .filter_map(|(_, event)| match event {
            TapEvent::Signaling(TapSignalingEvent::MoqtControl {
                direction,
                stream_id,
                msg_kind: "FETCH" | "REQUEST_OK",
                raw_bytes,
            }) => Some((
                *direction,
                *stream_id,
                Message::decode_exact(raw_bytes.clone()).unwrap(),
            )),
            _ => None,
        })
        .collect();
    let [
        (TapDir::Tx, sent, Message::Fetch(request)),
        (TapDir::Rx, received, Message::RequestOk(reply)),
    ] = controls.as_slice()
    else {
        panic!("expected one standalone FETCH and its acknowledgement");
    };
    assert_eq!(sent, received);
    assert_eq!(&request.track, track);
    assert_eq!(
        request.filter(),
        LocationFilter::AbsoluteRange { start, end }
    );
    if matches!(case, VideoFetch::LiveEdge) {
        assert_eq!(reply.largest_object(), Some(end));
    }
    // A catalog Fill shares this connection but can never satisfy this request.
    let fetched: Vec<_> = events
        .iter()
        .filter_map(|(_, event)| match event {
            TapEvent::TransportUnit {
                direction: TapDir::Rx,
                kind:
                    TapTransportKind::MoqObject {
                        request_id,
                        delivery: TapMoqDelivery::Fetch { .. },
                        group_id,
                        object_id,
                        ..
                    },
                ..
            } => Some((*request_id, *group_id, *object_id)),
            _ => None,
        })
        .collect();
    let expected: Vec<_> = (start.object.0..=end.object.0)
        .map(|object| (request.request_id.0, start.group.0, object))
        .collect();
    assert_eq!(fetched, expected);
}

async fn assert_video_fetch(config: MoqClientConfig, url: &str, tap: &MemoryTap, case: VideoFetch) {
    let published = tapped_media(tap);
    let mut starts: Vec<_> = published
        .iter()
        .filter_map(|(loc, header, _)| {
            let properties = LocObjectProperties::decode_exact(header.clone()).unwrap();
            LocHeaderView::from_object_properties(&properties.properties)
                .unwrap()
                .video_config
                .map(|_| *loc)
        })
        .collect();
    // Independent QUIC streams can reach the tap in a different order.
    starts.sort_unstable();
    let latest = *starts.last().expect("random access point in relay cache");
    let (start, count) = match case {
        VideoFetch::OpenPrefix(count) => (latest, count),
        VideoFetch::LiveEdge => (latest, 1),
        VideoFetch::ClosedGroup => {
            // Only the first GOP of the WebTransport fixture contains a P-frame.
            // The penultimate group is complete and consists of exactly one IDR.
            let [_, .., closed, _] = starts.as_slice() else {
                panic!("expected three video random access groups");
            };
            assert!(closed.group < latest.group);
            (*closed, 1)
        }
    };
    let end = Location {
        object: ObjectId(start.object.0 + count as u64 - 1),
        ..start
    };
    let track = FullTrackName::new(
        MoqTargetUrl::parse(url).unwrap().namespace().clone(),
        FullTrackName::VIDEO_TRACK_NAME,
    );
    let capture = MemoryTap::new();
    let batch = timeout(
        Duration::from_secs(5),
        MoqClient::new(config).with_tap(capture.clone()).fetch(
            url,
            FullTrackName::VIDEO_TRACK_NAME,
            LocationFilter::AbsoluteRange { start, end },
            GroupOrder::Ascending,
        ),
    )
    .await
    .expect("standalone FETCH deadline")
    .unwrap();
    batch.decode_result.unwrap();
    assert_fetch_exchange(&capture, &track, start, end, &case);
    assert!(batch.objects.iter().all(|item| item.track_name == track));
    let (objects, suffix) = batch.objects.split_at(count);
    // MOQT-23 §§3.2.2, 11.4.2. A known last object needs an EOG indicator.
    match (case, suffix) {
        (VideoFetch::OpenPrefix(_) | VideoFetch::LiveEdge, []) => {}
        (VideoFetch::ClosedGroup, [marker])
            if matches!(marker.record, FetchObjectRecord::EndOfGroup) => {}
        _ => panic!("unexpected FETCH suffix at {end:?}"),
    }
    let (config, frames) = batch
        .frame_prefix
        .split_first()
        .expect("missing configuration");
    assert!(matches!(config.frame, MediaFrame::VideoConfig { .. }));
    assert_eq!(frames.len(), count);
    for (offset, (item, frame)) in objects.iter().zip(frames).enumerate() {
        assert!(matches!(&frame.frame, MediaFrame::Video { frame_info, .. }
            if offset != 0 || frame_info.frame_type == FrameType::KeyFrame));
        let FetchObjectRecord::Object {
            group_id,
            object_id,
            payload,
            ..
        } = &item.record
        else {
            panic!("standalone FETCH missing a video object");
        };
        let location = Location {
            group: *group_id,
            object: *object_id,
        };
        assert_eq!(location.group, start.group);
        assert_eq!(location.object.0, start.object.0 + offset as u64);
        assert!(
            published
                .iter()
                .any(|(loc, _, data)| *loc == location && data == payload)
        );
    }
}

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
    assert_eq!(moq.object_relay_port, None);
}

#[tokio::test]
async fn object_relay_is_opt_in_and_releases_both_udp_listeners_on_shutdown() {
    let center = StreamCenter::new();
    let handle = center.handle();
    let mut tasks = ServiceTasks::new(center);
    let server = |object_relay_port| {
        MoqServer::new(
            MoqServerConfig {
                address: Ipv4Addr::LOCALHOST.into(),
                port: 0,
                object_relay_port,
                ..Default::default()
            },
            handle.clone(),
            server_utils::auth::AdmissionService::local_development(),
        )
    };
    let media_only = server(None).prepare(tasks.cancellation()).await.unwrap();
    assert_eq!(media_only.object_relay_port(), None);
    let fixed = media_only.bound_port();
    drop(media_only);

    // Reuse the released port as the fixed listener next to a dynamic media port.
    let both = server(Some(fixed))
        .prepare(tasks.cancellation())
        .await
        .unwrap();
    assert_eq!(both.object_relay_port(), Some(fixed));
    assert_ne!(both.bound_port(), 0);
    assert_ne!(both.bound_port(), fixed);
    let ports = [both.bound_port(), fixed];
    for port in ports {
        let error = UdpSocket::bind((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse);
    }
    tasks.start(|stop| both.run_until(stop));
    tasks.shutdown().await;
    for port in ports {
        UdpSocket::bind((Ipv4Addr::LOCALHOST, port)).await.unwrap();
    }
}

#[tokio::test]
async fn object_relay_rejects_conflicts_and_rolls_back_a_partial_bind() {
    let center = StreamCenter::new();
    let startup = tokio_util::sync::CancellationToken::new();
    let media = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let relay = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let media_addr = media.local_addr().unwrap();
    let relay_port = relay.local_addr().unwrap().port();
    let server = |port| {
        MoqServer::new(
            MoqServerConfig {
                address: media_addr.ip(),
                port,
                object_relay_port: Some(relay_port),
                ..Default::default()
            },
            center.handle(),
            server_utils::auth::AdmissionService::local_development(),
        )
    };
    // The port is occupied too. The duplicate must fail static validation first.
    let error = server(relay_port).prepare(&startup).await.err().unwrap();
    assert_eq!(
        yams_diagnostics::find_source::<std::io::Error>(&error)
            .unwrap()
            .kind(),
        std::io::ErrorKind::InvalidInput
    );
    drop(media);
    let error = server(media_addr.port())
        .prepare(&startup)
        .await
        .err()
        .unwrap();
    let report = yams_diagnostics::DiagnosticReport::capture(&error);
    assert_eq!(report.code(), "io.address_in_use");
    assert!(report.to_string().contains(&format!("port={relay_port}")));
    UdpSocket::bind(media_addr).await.unwrap();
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
            object_relay_port: None,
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

    // 2. Connect Native QUIC (`ALPN: moqt-23`) Publisher via `MoqClient`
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

    let av_pair = |ts_ms: u64, is_key: bool| {
        let nals = if is_key {
            vec![sps_nal.clone(), pps_nal.clone(), idr_nal.clone()]
        } else {
            vec![p_nal.clone()]
        };
        [
            MediaFrame::Video {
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
            },
            MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::OPUS,
                    FrameType::CodedFrames,
                    SampleRate::Hz48000,
                    SampleFormat::S16,
                    ChannelLayout::Stereo,
                    ts_ms * 1_000_000,
                ),
                payload: Bytes::from_static(&[0xf8, 0xff, 0xfe]),
            },
        ]
    };

    // GOP 0 + GOP 1 frames
    for (ts_ms, is_key) in [(0, true), (33, false), (66, true)] {
        for frame in av_pair(ts_ms, is_key) {
            pub_tx.send(frame).await.unwrap();
        }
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
    let mut wt_got_keyframes = 0usize;
    let mut wt_got_audio = 0usize;

    let mut ts_ms = 100u64;
    let mut tick = interval(Duration::from_millis(25));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let deadline = Instant::now() + Duration::from_secs(5);

    while Instant::now() < deadline
        && (!flv_got_vcfg
            || flv_got_video < 2
            || flv_got_audio < 1
            || !wt_got_vcfg
            || wt_got_keyframes < 1
            || wt_got_audio < 1)
    {
        tokio::select! {
            maybe_wt = wt_rx.next() => {
                if let Some(item) = maybe_wt {
                    match item.frame {
                        MediaFrame::VideoConfig { .. } => wt_got_vcfg = true,
                        MediaFrame::Video { frame_info, .. } if frame_info.frame_type == FrameType::KeyFrame => wt_got_keyframes += 1,
                        MediaFrame::Audio { .. } => wt_got_audio += 1,
                        _ => {}
                    }
                }
            }
            _ = tick.tick() => {
                for frame in av_pair(ts_ms, true) {
                    let _ = pub_tx.try_send(frame);
                }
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
    assert!(wt_got_vcfg && wt_got_keyframes >= 1 && wt_got_audio >= 1);

    // The server retains two groups. Stop the periodic source and wait for
    // each of the final two IDRs to reach the subscriber. Otherwise a queued
    // third group could legitimately evict the older one before FETCH.
    timeout(Duration::from_secs(5), async {
        for pts_ms in [ts_ms, ts_ms + 33] {
            for frame in av_pair(pts_ms, true) {
                pub_tx.send(frame).await.unwrap();
            }
            loop {
                let item = wt_rx.next().await.expect("WebTransport closed before IDR");
                if let MediaFrame::Video { frame_info, .. } = item.frame
                    && frame_info.timestamp.pts() == pts_ms * 1_000_000
                {
                    assert_eq!(frame_info.frame_type, FrameType::KeyFrame);
                    break;
                }
            }
        }
    })
    .await
    .expect("final video groups did not reach WebTransport");

    // Verify decoded MSF Catalog snapshot captured by subscriber's `MemoryTap` references an object-scoped video configuration
    let tap_events = sub_tap.snapshot();
    let found_catalog = tap_events.iter().any(|(_, ev)| match ev {
        TapEvent::Signaling(TapSignalingEvent::MsfCatalog { raw_json, .. }) => matches!(
            MsfCatalogDocument::from_json_slice(raw_json),
            Ok(MsfCatalogDocument::Snapshot(cat))
                if cat.is_complete.is_none() && cat.tracks.iter().any(|t| t.name == "video" && matches!(
                    cat.init_source(t),
                    Ok(Some(moq_formats::msf::MsfInitSource::ObjectProperty(moq_formats::loc::LocProperty::ID_VIDEO_CONFIG)))
                ))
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

    // 5. A standalone FETCH uses the publisher's existing object identities. Select a
    // completed group and the live edge, comparing each inclusive range byte-for-byte.
    let fetch = MoqClientConfig::default().with_pinned_sha256_hashes(vec![cert_hash]);
    assert_video_fetch(fetch.clone(), &wt_url, &sub_tap, VideoFetch::ClosedGroup).await;
    assert_video_fetch(fetch, &wt_url, &sub_tap, VideoFetch::LiveEdge).await;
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
