use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6},
    sync::Arc,
    time::Duration,
};

use http_server::{
    config::{MoqEndpointInfo, ProtocolEndpointInfo, ServerProtocolsInfo},
    server::HttpServer,
};
use moq_server::{config::MoqServerConfig, server::MoqServer};
use observability::ObservabilityHub;
use rtmp_server::{
    config::{ChunkSize, RtmpSessionConfig},
    server::RtmpServer,
};
use rtsp_server::server::RtspServer;
use server_utils::auth::{
    AdmissionService, StunAuthError, StunCredential, StunCredentialProvider, StunDecision,
    StunSecret,
};
use stream_center::stream_center::StreamCenter;
use tokio::{net::TcpListener, time::timeout};
use tokio_util::sync::CancellationToken;
use turn_server::server::TurnServer;
use webrtc_server::{
    config::{IceTcp, WebRtcServerConfig},
    server::WebRtcServer,
};
use yam_client::{
    cli::{
        AudioCodecExpect, FlvOutputMode, GlobalOpts, IcePolicyChoice, MatrixArgs, MatrixEgress,
        MatrixIngest, MoqUnderlayChoice, PaceMode, PipeArgs, ProtocolChoice, PullArgs,
        PullAssertions, PushArgs, PushSourceKind, RtspTransportMode, SyntheticArgs, TurnArgs,
        TurnPeerTransport, VideoCodecExpect, WhepModeChoice,
    },
    commands,
    pipeline::{run_fanout_pump, sinks::stats::spawn_stats_sink, sources::flv::spawn_flv_source},
};

#[path = "../../servers/utils/tests/support/services.rs"]
mod services_owner;
use services_owner::ServiceTasks;

struct TestServer {
    http_port: u16,
    rtmp_port: u16,
    rtsp_port: u16,
    moq_port: u16,
    observability: ObservabilityHub,
    tasks: ServiceTasks,
}

impl TestServer {
    async fn start() -> Self {
        let obs_hub = ObservabilityHub::with_defaults();
        let center = StreamCenter::with_observability(obs_hub.clone());
        let tx = center.handle();
        let mut tasks = ServiceTasks::new(center);
        let auth = AdmissionService::local_development();
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);

        let webrtc = WebRtcServer::new(
            WebRtcServerConfig {
                address: ip,
                port: 0,
                candidate_ips: "127.0.0.1".parse().unwrap(),
                ice_tcp: IceTcp::BestEffort,
                ..Default::default()
            },
            tx.clone(),
        )
        .with_observability(obs_hub.clone())
        .prepare()
        .await
        .unwrap();
        let signaling = webrtc.signaling();
        let webrtc_port = webrtc.bound_port();
        tasks.start(|stop| webrtc.run_until(stop));

        let rtmp_listener = TcpListener::bind((ip, 0)).await.unwrap();
        let rtmp_port = rtmp_listener.local_addr().unwrap().port();
        let rtmp = RtmpServer::new(
            rtmp_listener,
            RtmpSessionConfig {
                chunk_size: ChunkSize::try_from(60_000).unwrap(),
                write_timeout_ms: 10000,
                read_timeout_ms: 10000,
            },
            tx.clone(),
            auth.clone(),
        )
        .with_observability(obs_hub.clone());
        tasks.start(|stop| rtmp.run_until(stop));

        let rtsp_listener = TcpListener::bind((ip, 0)).await.unwrap();
        let rtsp_port = rtsp_listener.local_addr().unwrap().port();
        let rtsp = RtspServer::new(rtsp_listener, tx.clone(), auth.clone())
            .with_observability(obs_hub.clone());
        tasks.start(|stop| rtsp.run_until(stop));

        let moq = MoqServer::new(
            MoqServerConfig {
                address: ip,
                port: 0,
                ..Default::default()
            },
            tx.clone(),
            auth.clone(),
        )
        .with_observability(obs_hub.clone())
        .prepare(tasks.cancellation())
        .await
        .unwrap();
        let moq_port = moq.bound_port();
        let cert_hashes = moq.cert_hashes_handle();
        let initial_hashes = cert_hashes.current_sha256_hashes();
        tasks.start(|stop| moq.run_until(stop));

        let http_listener = TcpListener::bind((ip, 0)).await.unwrap();
        let http_port = http_listener.local_addr().unwrap().port();
        let http = HttpServer::try_new(http_listener, tx, Some(signaling), auth)
            .unwrap()
            .with_observability(obs_hub.clone())
            .with_protocols_info(ServerProtocolsInfo {
                version: "0.1.0".into(),
                http: ProtocolEndpointInfo {
                    enabled: true,
                    port: http_port,
                },
                https: Default::default(),
                http3: Default::default(),
                rtmp: ProtocolEndpointInfo {
                    enabled: true,
                    port: rtmp_port,
                },
                rtmps: Default::default(),
                rtsp: ProtocolEndpointInfo {
                    enabled: true,
                    port: rtsp_port,
                },
                rtsps: Default::default(),
                webrtc_udp: ProtocolEndpointInfo {
                    enabled: true,
                    port: webrtc_port,
                },
                moq: MoqEndpointInfo {
                    enabled: true,
                    port: moq_port,
                    object_relay_port: None,
                    webtransport_path: "/moq".into(),
                    cert_sha256_hashes: initial_hashes,
                },
                srt: Default::default(),
                rist: Default::default(),
                gb28181: Default::default(),
                monitoring: None,
            })
            .with_moq_cert_hashes_getter(Arc::new(move || cert_hashes.current_sha256_hashes()));
        tasks.start(|stop| http.run_until(stop));

        Self {
            http_port,
            rtmp_port,
            rtsp_port,
            moq_port,
            observability: obs_hub,
            tasks,
        }
    }

    fn http_base(&self) -> String {
        format!("http://127.0.0.1:{}", self.http_port)
    }

    async fn wait_stream_active(&self, stream: &str) {
        let cfg = yam_client::target::build_http_config(&GlobalOpts::default()).unwrap();
        let url = format!("{}/rest/v1/streams/live/{stream}", self.http_base());
        for _ in 0..80 {
            if let Ok(v) = yam_client::target::http_get_json(&url, &cfg).await
                && v["snapshot"]["video_frames_total"].as_u64().unwrap_or(0) > 0
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("stream live/{stream} did not become active in time");
    }

    async fn shutdown(self) {
        self.tasks.shutdown().await;
    }
}

fn vtm_transport(
    times_ms: &[u64],
) -> (bytes::BytesMut, usize, codec_common::video::VideoFrameUnit) {
    use bytes::BytesMut;
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        video::{VideoCodecCommon, VideoFrameInfo, reader::parse_to_nal_units},
    };
    use media_core::MediaFrame;
    use mpegts_adapter::MpegTsMuxer;

    // Repeat the VTM IDR (the second AUD starts at 364) so the TS demuxer
    // can establish an AU boundary without reaching end of stream.
    let vtm = include_bytes!("../../analyzer/inputs/tests/vtm.vvc");
    let key = parse_to_nal_units(&vtm[..364], VideoCodecCommon::VVC, None).unwrap();
    let mut mux = MpegTsMuxer::new(Default::default()).unwrap();
    let mut ts = BytesMut::new();
    let mut split = 0;
    for &ms in times_ms {
        split = ts.len();
        mux.push_frame(
            &MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::VVC,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_ms(ms),
                ),
                payload: key.clone(),
            },
            &mut ts,
        )
        .unwrap();
    }
    (ts, split, key)
}

#[tokio::test]
async fn vvc_http_ts_pipe_publishes_rtsp_and_records_a_replayed_picture() {
    use clap::Parser;
    use codec_common::video::VideoFrameUnit;
    use media_core::MediaFrame;
    use mpegts_adapter::MpegTsStreamDemuxEngine;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use yam_client::{
        cli::{ClientCli, Command},
        pipeline::sinks::stats::evaluate_assertions,
    };

    let (ts, split, key) = vtm_transport(&[0, 40, 80, 120]);
    let srv = TestServer::start().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let source = format!("http://{}/source.ts", listener.local_addr().unwrap());
    let publisher = format!("rtsp://127.0.0.1:{}/live/vvc", srv.rtsp_port);
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.ts");
    let output = dir.path().join("replay.ts");
    let pipe = ClientCli::try_parse_from([
        "yam_client",
        "pipe",
        "-i",
        &source,
        "--in-protocol",
        "httpts",
        "-o",
        &publisher,
        "-o",
        "stats",
        "-o",
        input.to_str().unwrap(),
    ])
    .unwrap();
    let Command::Pipe(args) = pipe.command else {
        unreachable!()
    };
    let watch = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = BufReader::new(&mut stream).lines();
        while let Some(line) = request.next_line().await.unwrap() {
            if line.is_empty() {
                break;
            }
        }
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            ts.len()
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        stream.write_all(&ts[..split]).await.unwrap();
        // Keep the publisher alive until the late subscriber gets the saved GOP.
        srv.wait_stream_active("vvc").await;
        let client = ClientCli::try_parse_from([
            "yam_client",
            "pull",
            &format!("{publisher}?replayGops=1"),
            "--max-frames",
            "1",
            "--expect-video",
            "vvc",
            "--min-video-frames",
            "1",
            "-o",
            output.to_str().unwrap(),
        ])
        .unwrap();
        let Command::Pull(play) = client.command else {
            unreachable!()
        };
        let assertions = play.assertions.clone();
        let pulled = commands::pull::execute(client.global, *play).await.unwrap();
        stream.write_all(&ts[split..]).await.unwrap();
        (pulled, assertions)
    };
    let (sent, (received, assertions)) = timeout(Duration::from_secs(15), async {
        tokio::join!(commands::pipe::execute(pipe.global, args), watch)
    })
    .await
    .unwrap();
    srv.shutdown().await;
    let report = sent.unwrap();
    assert_eq!(report.source.kind, "httpts");
    assert_eq!(report.sinks[0].kind, "rtsp-push");
    assert_eq!(report.sinks[0].frames_consumed, 4);
    assert_eq!(report.sinks[2].frames_consumed, 4);
    let source = report.sinks[1].stats.as_ref().unwrap();
    assert_eq!((source.video_config_count, source.video_frames), (1, 4));
    evaluate_assertions(source, &assertions).unwrap();
    let stats = received.sinks[0].stats.as_ref().unwrap();
    assert_eq!(stats.video_codec.as_deref(), Some("VVC"));
    assert_eq!(
        (
            stats.video_config_count,
            stats.video_frames,
            stats.video_keyframes
        ),
        (1, 1, 1)
    );
    assert_eq!(stats.bytes_total, key.bytes_cnt(4) as u64);
    evaluate_assertions(stats, &assertions).unwrap();
    assert!(
        evaluate_assertions(
            stats,
            &PullAssertions {
                expect_video: Some(VideoCodecExpect::Hevc),
                ..assertions
            }
        )
        .is_err()
    );
    let capture = &received.sinks[1];
    assert_eq!(capture.kind, "ts-file");
    assert_eq!(capture.frames_consumed, 1);
    assert_eq!(capture.detail.as_ref().unwrap()["keyframes"], 1);
    let recorded = std::fs::read(output).unwrap();
    assert_eq!(capture.bytes_sent, recorded.len() as u64);
    let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
    let mut frames = Vec::new();
    demux.push_bytes(&recorded, &mut frames).unwrap();
    demux.finish_eof(&mut frames).unwrap();
    let [MediaFrame::VideoConfig { .. }, picture] = frames.as_slice() else {
        panic!("expected precisely one configuration and one VVC picture");
    };
    assert!(picture.is_video_key_frame());
    let MediaFrame::Video {
        payload: VideoFrameUnit::Vvc { unit: recorded },
        ..
    } = picture
    else {
        unreachable!()
    };
    let VideoFrameUnit::Vvc { unit: original } = key else {
        unreachable!()
    };
    assert_eq!(recorded, &original);
}

#[tokio::test]
async fn synthetic_rtsp_push_answers_a_player_pli_before_the_next_gop() {
    use clap::Parser;
    use client_utils::sink::{ClientControl, TokioMpscMediaSink};
    use rtsp_client::client::RtspClient;
    use tokio::sync::mpsc;
    use yam_client::cli::{ClientCli, Command};

    let srv = TestServer::start().await;
    let url = format!("rtsp://127.0.0.1:{}/live/pli", srv.rtsp_port);
    // The natural keyframe interval (30 seconds) exceeds the entire publication.
    let cli = ClientCli::try_parse_from([
        "yam_client",
        "push",
        &url,
        "--gop",
        "900",
        "--size",
        "160x96",
        "--duration",
        "4s",
    ])
    .unwrap();
    let Command::Push(args) = cli.command else {
        unreachable!()
    };
    let watch = async {
        srv.wait_stream_active("pli").await;
        let (tx, mut frames) = mpsc::channel(64);
        let mut sink = TokioMpscMediaSink::new(tx);
        let (control, mut rx) = mpsc::channel(2);
        let request = async {
            // Wait beyond any startup PLI and the server's RTCP rate limit.
            let mut inter_frames = 0;
            while inter_frames < 24 {
                let frame = frames.recv().await.unwrap();
                if frame.is_video_key_frame() {
                    inter_frames = 0;
                } else if matches!(frame, media_core::MediaFrame::Video { .. }) {
                    inter_frames += 1;
                }
            }
            control.send(ClientControl::RequestKeyFrame).await.unwrap();
            timeout(Duration::from_secs(2), async {
                while !frames.recv().await.unwrap().is_video_key_frame() {}
            })
            .await
            .expect("the synthetic encoder did not answer the player's PLI");
            control.send(ClientControl::Stop).await.unwrap();
        };
        let (result, ()) = tokio::join!(
            RtspClient::default().pull(&url, &mut sink, Some(&mut rx)),
            request,
        );
        result.unwrap();
    };
    let (push, ()) = timeout(Duration::from_secs(10), async {
        tokio::join!(commands::push::execute(cli.global, args), watch)
    })
    .await
    .unwrap();
    push.unwrap();
    srv.shutdown().await;
}

#[tokio::test]
async fn rtsp_tap_scopes_standalone_pull_and_each_pipe_output() {
    use std::collections::{HashMap, HashSet};

    use clap::Parser;
    use stream_types::tap_archive::{
        DeliveryStep, Direction, MediaKind, PacketSummary, SessionRole, TapRecord, TapSummary,
    };
    use yam_client::cli::{ClientCli, Command};

    let srv = TestServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let input = format!("rtsp://127.0.0.1:{}/live/tap_private_input", srv.rtsp_port);
    let publisher = ClientCli::try_parse_from([
        "yam_client",
        "push",
        &input,
        "--size",
        "160x96",
        "--audio",
        "none",
        "--gop",
        "6",
        "--duration",
        "4s",
    ])
    .unwrap();
    let Command::Push(args) = publisher.command else {
        unreachable!()
    };
    let observe = async {
        srv.wait_stream_active("tap_private_input").await;
        // No recording outputs: keep the real live queue active. With capture
        // off the same fanout must still deliver the requested six pictures.
        for (outputs, capture) in [(0, true), (1, true), (2, true), (2, false)] {
            let path = dir.path().join(format!("pipe-{outputs}-{capture}.jsonl"));
            let mut cli = vec!["yam_client".to_string()];
            if outputs == 0 {
                cli.extend(["pull".to_string(), input.clone()]);
            } else {
                cli.extend(["pipe".to_string(), "--input".to_string(), input.clone()]);
                for ordinal in 0..outputs {
                    cli.extend([
                        "--output".to_string(),
                        format!(
                            "rtsp://127.0.0.1:{}/live/tap_private_{outputs}_{capture}_{ordinal}",
                            srv.rtsp_port
                        ),
                    ]);
                }
            }
            cli.extend(["--max-frames", "6", "--rtsp-transport", "tcp"].map(str::to_owned));
            if capture {
                cli.extend(["--tap-out".to_string(), path.display().to_string()]);
            }
            let cli = ClientCli::try_parse_from(cli).unwrap();
            let report = match cli.command {
                Command::Pull(args) => commands::pull::execute(cli.global, *args).await,
                Command::Pipe(args) => commands::pipe::execute(cli.global, args).await,
                _ => unreachable!(),
            }
            .unwrap();
            assert_eq!(report.frames_forwarded, 6);
            if outputs != 0 {
                assert_eq!(report.sinks.len(), outputs);
                assert!(report.sinks.iter().all(|sink| sink.frames_consumed == 6));
            }
            if !capture {
                assert!(!path.exists());
                continue;
            }
            let text = std::fs::read_to_string(path).unwrap();
            assert!(text.ends_with('\n'));
            assert!(!text.contains("tap_private"));
            assert!(!text.contains("rtsp://"));
            assert!(!text.contains("a=rtpmap"));
            assert!(!text.contains("a=fmtp"));
            let rows: Vec<_> = text
                .lines()
                .map(|line| serde_json::from_str::<TapRecord>(line).unwrap())
                .collect();
            let mut sessions = HashMap::new();
            let mut frames = HashMap::<u64, HashSet<_>>::new();
            let mut units = HashMap::new();
            let mut received_sdp = HashSet::new();
            let mut tracks = HashMap::new();
            let mut admitted = false;
            let mut live = false;
            let mut flushed = false;
            for (index, row) in rows.iter().enumerate() {
                assert_eq!(row.event_seq.get(), index as u64 + 1);
                let session = row.session_id;
                assert_eq!(
                    *sessions.entry(session).or_insert(row.session_role),
                    row.session_role
                );
                match &row.summary {
                    TapSummary::Sdp {
                        negotiation,
                        direction,
                        ..
                    } => match row.session_role {
                        SessionRole::Pull => {
                            assert_eq!(*direction, Direction::Rx);
                            received_sdp.insert((session, negotiation.unwrap()));
                        }
                        SessionRole::Push => {
                            assert_eq!(*direction, Direction::Tx);
                            assert!(negotiation.is_none());
                        }
                    },
                    TapSummary::RtpTrackConfigured(config) => {
                        assert_eq!(row.session_role, SessionRole::Pull);
                        assert!(received_sdp.contains(&(session, config.negotiation)));
                        assert_eq!(config.codec, MediaKind::Video);
                        assert_eq!(config.clock_rate, 90_000);
                        let key = (session, config.negotiation, config.track_key);
                        assert!(tracks.insert(key, config.primary.payload_type).is_none());
                    }
                    TapSummary::RtpAdmission { source, .. } => {
                        let key = (session, source.negotiation.unwrap(), source.track_key);
                        let pt = tracks[&key];
                        assert_eq!(units[&(session, source.unit)], (Direction::Rx, pt));
                        admitted = true;
                    }
                    TapSummary::TransportUnit {
                        id,
                        packet: PacketSummary::Rtp { payload_type, .. },
                        direction,
                        ..
                    } => {
                        assert!(
                            units
                                .insert((session, *id), (*direction, *payload_type))
                                .is_none()
                        );
                    }
                    TapSummary::FrameLineage {
                        frame_seq,
                        unit_ids,
                        ..
                    } if !unit_ids.is_empty() => {
                        assert!(frames.entry(*frame_seq).or_default().insert(session));
                    }
                    TapSummary::LiveQueue(_) => {
                        assert_eq!(row.session_role, SessionRole::Pull);
                        live = true;
                    }
                    TapSummary::FrameDelivery {
                        step: DeliveryStep::Flushed,
                        ..
                    } => {
                        assert_eq!(row.session_role, SessionRole::Pull);
                        flushed = true;
                    }
                    _ => {}
                }
            }
            assert!(live && flushed && admitted);
            assert_eq!(sessions.len(), outputs + 1);
            assert_eq!(
                sessions
                    .values()
                    .filter(|role| **role == SessionRole::Pull)
                    .count(),
                1
            );
            // Reusing a local frame number in all clients is expected. Every
            // ordered contributor must resolve in its own direction and scope.
            assert!(frames.values().any(|ids| ids.len() == sessions.len()));
            for row in rows {
                if let TapSummary::FrameLineage { unit_ids, .. } = row.summary {
                    let expected = match row.session_role {
                        SessionRole::Pull => Direction::Rx,
                        SessionRole::Push => Direction::Tx,
                    };
                    for id in unit_ids {
                        assert_eq!(units[&(row.session_id, id)].0, expected);
                    }
                }
            }
        }
    };
    let (push, ()) = timeout(Duration::from_secs(12), async {
        tokio::join!(commands::push::execute(publisher.global, args), observe)
    })
    .await
    .unwrap();
    push.unwrap();
    srv.shutdown().await;
}

#[tokio::test]
async fn http_and_ws_taps_keep_container_units_distinct_from_their_envelopes() {
    use std::collections::HashMap;

    use clap::Parser;
    use stream_types::tap_archive::{Direction, PacketSummary, SessionRole, TapRecord, TapSummary};
    use yam_client::cli::{ClientCli, Command};

    let srv = TestServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let publisher = ClientCli::try_parse_from([
        "yam_client",
        "push",
        &format!("rtsp://127.0.0.1:{}/live/container", srv.rtsp_port),
        "--size",
        "160x96",
        "--audio",
        "none",
        "--gop",
        "6",
        "--duration",
        "4s",
    ])
    .unwrap();
    let Command::Push(args) = publisher.command else {
        unreachable!()
    };
    let observe = async {
        srv.wait_stream_active("container").await;
        for (format, suffix, route) in [
            ("httpflv", "flv", "live_stream/v1"),
            ("httpfmp4", "mp4", "fmp4/v1"),
        ] {
            for (ws, pipe) in [(false, false), (true, false), (true, true)] {
                let input = if ws {
                    let kind = if suffix == "flv" { "flv" } else { "fmp4" };
                    format!(
                        "ws://127.0.0.1:{}/ws/v1/{kind}/live/container.{suffix}",
                        srv.http_port
                    )
                } else {
                    format!("{}/{route}/live/container.{suffix}", srv.http_base())
                };
                let output = format!("rtsp://127.0.0.1:{}/live/{suffix}_out", srv.rtsp_port);
                let path = dir.path().join(format!("{suffix}-{ws}-{pipe}.jsonl"));
                let mut cli = vec!["yam_client"];
                if pipe {
                    cli.extend(["pipe", "--input", &input, "--output", &output]);
                } else {
                    cli.extend(["pull", &input, "--protocol", format]);
                }
                cli.extend(["--max-frames", "4", "--tap-out", path.to_str().unwrap()]);
                let cli = ClientCli::try_parse_from(cli).unwrap();
                let report = match cli.command {
                    Command::Pull(args) => commands::pull::execute(cli.global, *args).await,
                    Command::Pipe(args) => commands::pipe::execute(cli.global, args).await,
                    _ => unreachable!(),
                }
                .unwrap();
                assert_eq!(report.frames_forwarded, 4);
                let mut units = HashMap::new();
                let mut envelopes = 0;
                let mut contributions = 0;
                let mut sent = false;
                for line in std::fs::read_to_string(path).unwrap().lines() {
                    let row = serde_json::from_str::<TapRecord>(line).unwrap();
                    match row.summary {
                        TapSummary::TransportUnit {
                            id,
                            packet,
                            direction,
                            ..
                        } => {
                            assert!(
                                units
                                    .insert((row.session_id, id), (direction, packet))
                                    .is_none(),
                                "duplicate unit {id} for {input}"
                            );
                            if matches!(packet, PacketSummary::WebSocketFrame { .. }) {
                                envelopes += 1;
                            }
                        }
                        TapSummary::FrameLineage { unit_ids, .. } => {
                            for id in unit_ids {
                                let (dir, packet) = units[&(row.session_id, id)];
                                match row.session_role {
                                    SessionRole::Pull => {
                                        assert_eq!(dir, Direction::Rx);
                                        assert!(matches!(
                                            (suffix, packet),
                                            ("flv", PacketSummary::FlvTag { .. })
                                                | ("mp4", PacketSummary::IsobmffBox)
                                        ));
                                        contributions += 1;
                                    }
                                    SessionRole::Push => {
                                        assert_eq!(dir, Direction::Tx);
                                        sent = true;
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
                assert_eq!(envelopes > 0, ws);
                assert!(contributions > 0);
                assert_eq!(sent, pipe);
            }
        }
    };
    let (push, ()) = timeout(Duration::from_secs(12), async {
        tokio::join!(commands::push::execute(publisher.global, args), observe)
    })
    .await
    .unwrap();
    push.unwrap();
    srv.shutdown().await;
}

#[tokio::test]
async fn push_and_pull_with_assertions_and_flv_capture() {
    let srv = TestServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let flv_out = dir.path().join("capture.flv");
    let tap_out = dir.path().join("tap.jsonl");

    let push_url = format!("rtmp://127.0.0.1:{}/live/e2e_push_pull", srv.rtmp_port);
    let push_handle = tokio::spawn(commands::push::execute(
        GlobalOpts::default(),
        PushArgs {
            target: push_url,
            protocol: None,
            source: PushSourceKind::Synthetic,
            input: None,
            ivf_pts_as_dts: None,
            input_rate: None,
            loop_input: false,
            pace: PaceMode::Realtime,
            video_track: None,
            audio_track: None,
            duration: Some(Duration::from_secs(4)),
            synthetic: SyntheticArgs::default(),
            rtsp_transport: RtspTransportMode::Tcp,
            ice_policy: IcePolicyChoice::UdpAndTcp,
            ice_servers: Vec::new(),
            ice_restart_after: None,
            ice_restart_rebind: false,
            moq_underlay: MoqUnderlayChoice::Auto,
            moq_publish_mode: yam_client::cli::MoqPublishModeChoice::Publish,
        },
    ));

    srv.wait_stream_active("e2e_push_pull").await;

    let pull_url = format!(
        "http://127.0.0.1:{}/live_stream/v1/live/e2e_push_pull.flv?flv=enhanced",
        srv.http_port
    );
    let pull_rep = timeout(
        Duration::from_secs(8),
        commands::pull::execute(
            GlobalOpts {
                tap_out: Some(tap_out.clone()),
                ..Default::default()
            },
            PullArgs {
                source: pull_url,
                protocol: Some(ProtocolChoice::Httpflv),
                output: Some(flv_out.clone()),
                out_format: None,
                flv_mode: FlvOutputMode::Enhanced,
                discard: false,
                duration: Some(Duration::from_millis(1200)),
                max_frames: None,
                timeout: None,
                assertions: PullAssertions {
                    expect_video: Some(VideoCodecExpect::H264),
                    expect_audio: Some(AudioCodecExpect::Opus),
                    min_video_frames: Some(5),
                    min_audio_frames: Some(5),
                    max_ttff_ms: Some(3000),
                    check_monotonic_pts: true,
                },
                rtsp_transport: RtspTransportMode::Tcp,
                whep_mode: WhepModeChoice::ClientOffer,
                ice_policy: IcePolicyChoice::UdpAndTcp,
                ice_servers: Vec::new(),
                layer: None,
                switch_layer_after: Vec::new(),
                auto_layer_after: None,
                request_keyframe_after: None,
                ice_restart_after: None,
                ice_restart_rebind: false,
                moq_underlay: MoqUnderlayChoice::Auto,
                moq: Default::default(),
            },
        ),
    )
    .await
    .unwrap()
    .unwrap();

    let stats = pull_rep.sinks[0].stats.as_ref().unwrap();
    assert_eq!(stats.video_codec.as_deref(), Some("H264"));
    assert_eq!(stats.audio_codec.as_deref(), Some("OPUS"));
    assert!(stats.video_frames >= 5);
    assert!(stats.audio_frames >= 5);

    let flv_meta = std::fs::metadata(&flv_out).unwrap();
    assert!(flv_meta.len() > 100);
    let tap_text = std::fs::read_to_string(&tap_out).unwrap();
    assert!(!tap_text.trim().is_empty());

    // Re-read captured FLV through FlvSource to prove container validity.
    let cancel = CancellationToken::new();
    let flv_src = spawn_flv_source(
        flv_out.display().to_string(),
        false,
        PaceMode::Asap,
        cancel.clone(),
    )
    .unwrap();
    let check_sink = spawn_stats_sink("verify");
    let check_rep = run_fanout_pump(flv_src, vec![check_sink], None, None, cancel)
        .await
        .unwrap();
    let check_stats = check_rep.sinks[0].stats.as_ref().unwrap();
    assert_eq!(check_stats.video_codec.as_deref(), Some("H264"));
    assert_eq!(check_stats.audio_codec.as_deref(), Some("OPUS"));

    let _ = push_handle.await.unwrap().unwrap();
    srv.shutdown().await;
}

#[tokio::test]
async fn pipe_relays_live_stream_to_multiple_sinks() {
    let srv = TestServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let flv_out = dir.path().join("pipe_tee.flv");

    let push_src_url = format!("rtmp://127.0.0.1:{}/live/pipe_in", srv.rtmp_port);
    let push_handle = tokio::spawn(commands::push::execute(
        GlobalOpts::default(),
        PushArgs {
            target: push_src_url.clone(),
            protocol: None,
            source: PushSourceKind::Synthetic,
            input: None,
            ivf_pts_as_dts: None,
            input_rate: None,
            loop_input: false,
            pace: PaceMode::Realtime,
            video_track: None,
            audio_track: None,
            duration: Some(Duration::from_secs(8)),
            synthetic: SyntheticArgs::default(),
            rtsp_transport: RtspTransportMode::Tcp,
            ice_policy: IcePolicyChoice::UdpAndTcp,
            ice_servers: Vec::new(),
            ice_restart_after: None,
            ice_restart_rebind: false,
            moq_underlay: MoqUnderlayChoice::Auto,
            moq_publish_mode: yam_client::cli::MoqPublishModeChoice::Publish,
        },
    ));

    srv.wait_stream_active("pipe_in").await;

    let rtsp_relay_url = format!("rtsp://127.0.0.1:{}/live/pipe_out", srv.rtsp_port);
    let pipe_handle = tokio::spawn(commands::pipe::execute(
        GlobalOpts::default(),
        PipeArgs {
            input: push_src_url,
            outputs: vec![rtsp_relay_url.clone(), flv_out.display().to_string()],
            in_format: None,
            out_format: None,
            in_protocol: None,
            out_protocol: None,
            ivf_pts_as_dts: None,
            input_rate: None,
            loop_input: false,
            pace: PaceMode::Realtime,
            video_track: None,
            audio_track: None,
            flv_mode: FlvOutputMode::Enhanced,
            duration: Some(Duration::from_secs(5)),
            max_frames: None,
            synthetic: SyntheticArgs::default(),
            rtsp_transport: RtspTransportMode::Tcp,
            whep_mode: WhepModeChoice::ClientOffer,
            ice_policy: IcePolicyChoice::UdpAndTcp,
            ice_servers: Vec::new(),
            moq_underlay: MoqUnderlayChoice::Auto,
            moq_publish_mode: yam_client::cli::MoqPublishModeChoice::Publish,
        },
    ));

    srv.wait_stream_active("pipe_out").await;

    let pull_rep = timeout(
        Duration::from_secs(8),
        commands::pull::execute(
            GlobalOpts::default(),
            PullArgs {
                source: rtsp_relay_url,
                protocol: None,
                output: None,
                out_format: None,
                flv_mode: FlvOutputMode::Enhanced,
                discard: false,
                duration: Some(Duration::from_millis(1200)),
                max_frames: None,
                timeout: None,
                assertions: PullAssertions::default(),
                rtsp_transport: RtspTransportMode::Tcp,
                whep_mode: WhepModeChoice::ClientOffer,
                ice_policy: IcePolicyChoice::UdpAndTcp,
                ice_servers: Vec::new(),
                layer: None,
                switch_layer_after: Vec::new(),
                auto_layer_after: None,
                request_keyframe_after: None,
                ice_restart_after: None,
                ice_restart_rebind: false,
                moq_underlay: MoqUnderlayChoice::Auto,
                moq: Default::default(),
            },
        ),
    )
    .await
    .unwrap()
    .unwrap();

    let stats = pull_rep.sinks[0].stats.as_ref().unwrap();
    assert_eq!(stats.video_codec.as_deref(), Some("H264"));
    assert_eq!(stats.audio_codec.as_deref(), Some("OPUS"));
    assert!(stats.video_frames >= 5);

    let pipe_rep = pipe_handle.await.unwrap().unwrap();
    assert_eq!(pipe_rep.sinks.len(), 2);
    let relay = pipe_rep
        .sinks
        .iter()
        .find(|sink| sink.kind == "rtsp-push")
        .unwrap();
    let origin = format!("rtsp://127.0.0.1:{}", srv.rtsp_port);
    for (target, detail) in [
        (&pull_rep.source.target, &pull_rep.source.detail),
        (&relay.target, &relay.detail),
    ] {
        assert_eq!(target.as_deref(), Some(origin.as_str()));
        let detail = detail.as_ref().unwrap();
        assert_eq!(detail["session_established"], true);
        assert!(detail.get("session_id").is_none());
    }
    assert!(std::fs::metadata(&flv_out).unwrap().len() > 100);

    let _ = push_handle.await.unwrap().unwrap();
    srv.shutdown().await;
}

const MATRIX_ALL_EGRESSES: &[MatrixEgress] = &[
    MatrixEgress::Httpflv,
    MatrixEgress::HttpflvStd,
    MatrixEgress::HttpflvStdRejectAudio,
    MatrixEgress::Httpfmp4,
    MatrixEgress::Hls,
    MatrixEgress::HlsTs,
    MatrixEgress::Dash,
    MatrixEgress::DashIsoff,
    MatrixEgress::Rtmp,
    MatrixEgress::Rtsp,
    MatrixEgress::Whep,
    MatrixEgress::WhepServerOffer,
    MatrixEgress::MoqQuic,
    MatrixEgress::MoqWt,
];

async fn run_matrix_slice(
    ingest: Vec<MatrixIngest>,
    egress: Vec<MatrixEgress>,
    include_advanced: bool,
    stream_prefix: &str,
    expected_total: usize,
) {
    let srv = TestServer::start().await;
    let report = timeout(
        Duration::from_secs(90),
        commands::matrix::execute(
            GlobalOpts::default(),
            MatrixArgs {
                http: srv.http_base(),
                rtmp_port: Some(srv.rtmp_port),
                rtsp_port: Some(srv.rtsp_port),
                moq_port: Some(srv.moq_port),
                ingest,
                egress,
                include_advanced,
                stream_prefix: stream_prefix.into(),
                case_duration: Duration::from_millis(3000),
            },
        ),
    )
    .await
    .unwrap()
    .unwrap();

    let failed: Vec<_> = report
        .cases
        .iter()
        .filter(|c| !c.passed)
        .map(|c| format!("{}: {:?}", c.name, c.error))
        .collect();
    assert_eq!(report.entry.status, "ready");
    assert_eq!(
        (report.failed, report.blocked),
        (0, 0),
        "matrix failures {failed:?}"
    );
    assert_eq!(report.total, expected_total);
    assert_eq!(report.passed, expected_total);
    assert!(report.cases.iter().all(|c| c.introspected && c.cleaned_up));
    for case in &report.cases {
        if matches!(case.egress.as_str(), "MoqWt" | "MoqQuic") {
            let moq = &case.playback.as_ref().unwrap()["moq"];
            assert_eq!(moq["setup_progress"], "subscribed", "{}", case.name);
            for field in ["bytes_received", "bytes_sent", "frames_delivered"] {
                assert!(
                    moq[field].as_u64().is_some_and(|n| n > 0),
                    "{} {field}",
                    case.name
                );
            }
        }
        if matches!(case.ingest.as_str(), "MoqWt" | "MoqQuic") {
            let moq = &case.publisher.as_ref().unwrap()["moq"];
            assert_eq!(moq["setup_progress"], "publish_ready", "{}", case.name);
            assert!(moq["frames_published"].as_u64().is_some_and(|n| n > 0));
        }
    }
    let json = serde_json::to_string(&report).unwrap();
    assert!(!json.contains("127.0.0.1") && !json.contains(stream_prefix));
    srv.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn matrix_failed_publisher_blocks_egresses_without_attempting_them() {
    use yam_client::commands::matrix::MatrixStage;
    let srv = TestServer::start().await;
    // Accept exactly one publishing connection and close it during the
    // handshake. An RTMP pull would create an unwanted second connection.
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let run = commands::matrix::execute(
        GlobalOpts::default(),
        MatrixArgs {
            http: srv.http_base(),
            rtmp_port: Some(port),
            rtsp_port: None,
            moq_port: None,
            ingest: vec![MatrixIngest::Rtmp],
            egress: vec![MatrixEgress::Rtmp, MatrixEgress::Whep],
            include_advanced: false,
            stream_prefix: "matrix_blocked_pub".into(),
            case_duration: Duration::from_secs(1),
        },
    );
    let (result, ()) = timeout(Duration::from_secs(12), async {
        tokio::join!(run, async {
            drop(listener.accept().await.unwrap());
        })
    })
    .await
    .unwrap();
    let report = result.unwrap();
    assert_eq!(
        (report.total, report.passed, report.failed, report.blocked),
        (2, 0, 0, 2)
    );
    for case in report.cases {
        assert_eq!(case.stage, Some(MatrixStage::Publish));
        assert!(case.blocked() && !case.passed && !case.introspected && case.cleaned_up);
        assert!(case.error.is_some() && case.stats.is_none() && case.playback.is_none());
    }
    assert!(
        timeout(Duration::from_millis(100), listener.accept())
            .await
            .is_err()
    );
    srv.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn matrix_cmaf_ingest_to_all_egresses() {
    run_matrix_slice(
        vec![MatrixIngest::Cmaf],
        MATRIX_ALL_EGRESSES.to_vec(),
        false,
        "e2e_mtx_cmaf",
        MATRIX_ALL_EGRESSES.len(),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn matrix_rtmp_ingest_to_all_egresses() {
    run_matrix_slice(
        vec![MatrixIngest::Rtmp],
        MATRIX_ALL_EGRESSES.to_vec(),
        false,
        "e2e_mtx_rtmp",
        MATRIX_ALL_EGRESSES.len(),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn matrix_rtsp_ingest_to_all_egresses() {
    run_matrix_slice(
        vec![MatrixIngest::Rtsp],
        MATRIX_ALL_EGRESSES.to_vec(),
        false,
        "e2e_mtx_rtsp",
        MATRIX_ALL_EGRESSES.len(),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn matrix_whip_ingest_to_all_egresses() {
    run_matrix_slice(
        vec![MatrixIngest::Whip],
        MATRIX_ALL_EGRESSES.to_vec(),
        false,
        "e2e_mtx_whip",
        MATRIX_ALL_EGRESSES.len(),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn matrix_moq_quic_ingest_to_all_egresses() {
    run_matrix_slice(
        vec![MatrixIngest::MoqQuic],
        MATRIX_ALL_EGRESSES.to_vec(),
        false,
        "e2e_mtx_moqq",
        MATRIX_ALL_EGRESSES.len(),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn matrix_moq_wt_ingest_to_all_egresses() {
    run_matrix_slice(
        vec![MatrixIngest::MoqWt],
        MATRIX_ALL_EGRESSES.to_vec(),
        false,
        "e2e_mtx_moqwt",
        MATRIX_ALL_EGRESSES.len(),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn matrix_verifies_advanced_scenarios() {
    run_matrix_slice(vec![], vec![], true, "e2e_mtx_adv", 4).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turn_command_verifies_allocation_and_udp_echo() {
    use std::time::Instant;
    use turn_proto::engine::{TurnClientEngine, TurnClientEvent, TurnParameters, TurnRelease};
    #[derive(Debug)]
    struct TestTurnAuth;

    impl StunCredentialProvider for TestTurnAuth {
        fn lookup<'a>(
            &'a self,
            request: &'a server_utils::auth::StunAuthRequest,
        ) -> server_utils::auth::StunAuthFuture<'a> {
            Box::pin(async move {
                match &request.credential {
                    StunCredential {
                        username: Some(u), ..
                    } if u == "alice" => {
                        Ok(StunDecision::Verify(StunSecret::long_term_from_password(
                            "alice",
                            "yams.local",
                            "nonce-e2e",
                            "secret",
                        )))
                    }
                    _ => Err(StunAuthError::challenge("yams.local", "nonce-e2e")),
                }
            })
        }
    }

    let turn_sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let turn_addr = turn_sock.local_addr().unwrap();
    let turn_srv = TurnServer::new(
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
        SocketAddrV6::new(Ipv6Addr::LOCALHOST, 0, 0, 0),
        Arc::new(TestTurnAuth),
    )
    .with_peer_policy(turn_server::allocation_engine::RelayPeerPolicy::AllowLoopback);
    let stop = CancellationToken::new();
    let srv_task = tokio::spawn(turn_srv.from_udp(turn_sock).serve(stop.clone()));

    // Keep a second live allocation while a different UDP client leaves
    // immediately after sending REFRESH(0). On Windows the abandoned reply
    // can cause WSAECONNRESET on the shared listening socket.
    let allocate = || async {
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut engine =
            TurnClientEngine::new(TurnParameters::new(turn_addr, "alice", "secret"), false);
        let allocate = engine.start_allocate(Instant::now()).unwrap();
        socket.send_to(&allocate, turn_addr).await.unwrap();
        let mut buf = [0; 2048];
        loop {
            let (n, from) = socket.recv_from(&mut buf).await.unwrap();
            let poll = engine.handle_packet(Instant::now(), from, &buf[..n]);
            for tx in poll.transmits {
                socket.send_to(&tx, turn_addr).await.unwrap();
            }
            if matches!(poll.events.as_slice(), [TurnClientEvent::Allocated { .. }]) {
                return (socket, engine);
            }
            assert!(poll.events.is_empty(), "{:?}", poll.events);
        }
    };
    timeout(Duration::from_secs(5), async {
        let (survivor, mut engine) = allocate().await;
        let (leaving, mut other) = allocate().await;
        let delete = other.start_deallocate(Instant::now()).unwrap().unwrap();
        leaving.send_to(&delete, turn_addr).await.unwrap();
        drop(leaving);
        tokio::time::sleep(Duration::from_millis(350)).await;
        assert!(
            !srv_task.is_finished(),
            "another client's departure stopped the listener"
        );
        let delete = engine.start_deallocate(Instant::now()).unwrap().unwrap();
        survivor.send_to(&delete, turn_addr).await.unwrap();
        let mut buf = [0; 2048];
        // Drop the first reply and retransmit once after the route was retired.
        survivor.recv_from(&mut buf).await.unwrap();
        let deadline = engine.next_timeout().unwrap();
        tokio::time::sleep_until(deadline.into()).await;
        let retry = engine.handle_timeout(Instant::now());
        assert_eq!(retry.transmits.len(), 1);
        survivor
            .send_to(&retry.transmits[0], turn_addr)
            .await
            .unwrap();
        let (n, from) = survivor.recv_from(&mut buf).await.unwrap();
        let reply = engine.handle_packet(Instant::now(), from, &buf[..n]);
        assert!(
            matches!(
                reply.events.as_slice(),
                [TurnClientEvent::Deallocated(TurnRelease::AlreadyAbsent)]
            ),
            "{:?}",
            reply.events
        );
    })
    .await
    .expect("the independent allocation must be releasable");

    for payload_bytes in [8, 512, 1200].into_iter().cycle().take(9) {
        let report = timeout(
            Duration::from_secs(8),
            commands::turn::execute(TurnArgs {
                server: format!("turn://{turn_addr}"),
                username: "alice".into(),
                password: "secret".into(),
                peer_transport: TurnPeerTransport::Udp,
                peer: None,
                bind: "127.0.0.1:0".parse().unwrap(),
                count: 10,
                payload_bytes,
                timeout: Duration::from_secs(5),
            }),
        )
        .await
        .unwrap()
        .unwrap();

        assert_eq!(report.packets_sent, 10);
        assert_eq!(report.packets_received, 10);
        assert_eq!(report.release, "confirmed");
        assert!(!report.relayed_addr.is_empty());
        assert!(!srv_task.is_finished());
    }

    stop.cancel();
    srv_task.await.unwrap().unwrap();
}

#[tokio::test]
async fn e2e_turn_tls_dtls_and_rfc6062_command() {
    use server_utils::{
        auth::{StunAuthError, StunAuthFuture, StunAuthRequest, StunCredentialProvider},
        tls::{CertificateSource, ServerTlsConfig},
    };
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6};
    use tokio_util::sync::CancellationToken;

    #[derive(Debug)]
    struct TestTurnAuth;

    impl StunCredentialProvider for TestTurnAuth {
        fn lookup<'a>(&'a self, request: &'a StunAuthRequest) -> StunAuthFuture<'a> {
            Box::pin(async move {
                if request.credential.username.as_deref() == Some("alice") {
                    Ok(server_utils::auth::StunDecision::Verify(
                        server_utils::auth::StunSecret::long_term_from_password(
                            "alice",
                            "yams.local",
                            "nonce-tls",
                            "secret",
                        ),
                    ))
                } else {
                    Err(StunAuthError::challenge("yams.local", "nonce-tls"))
                }
            })
        }
    }

    let acceptor = ServerTlsConfig::new(CertificateSource::Ephemeral)
        .with_san_names(vec!["localhost".to_owned()])
        .prepare()
        .await
        .unwrap();
    let dtls_cert = acceptor.resolver().current_dtls_certificate().unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(rustls_pki_types::CertificateDer::from(
            dtls_cert.certificate.clone(),
        ))
        .unwrap();
    let ca_tls = client_utils::tls::ClientTlsConfig::with_roots(Arc::new(roots));

    let stop = CancellationToken::new();
    let dtls_sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let dtls_addr = dtls_sock.local_addr().unwrap();
    let dtls_srv = TurnServer::new(
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
        SocketAddrV6::new(Ipv6Addr::LOCALHOST, 0, 0, 0),
        Arc::new(TestTurnAuth),
    )
    .with_peer_policy(turn_server::allocation_engine::RelayPeerPolicy::AllowLoopback)
    .with_dtls(dtls_cert);
    let dtls_task = tokio::spawn(dtls_srv.from_udp(dtls_sock).serve(stop.clone()));

    let tls_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tls_addr = tls_listener.local_addr().unwrap();
    let tls_srv = TurnServer::new(
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
        SocketAddrV6::new(Ipv6Addr::LOCALHOST, 0, 0, 0),
        Arc::new(TestTurnAuth),
    )
    .with_peer_policy(turn_server::allocation_engine::RelayPeerPolicy::AllowLoopback)
    .with_tls(acceptor);
    let tls_task = tokio::spawn(tls_srv.from_tcp(tls_listener).serve(stop.clone()));

    let cases = [
        (
            format!("turns://{dtls_addr}?transport=udp"),
            TurnPeerTransport::Udp,
            "dtls",
            "udp",
        ),
        (
            format!("turns://{tls_addr}?transport=tcp"),
            TurnPeerTransport::Udp,
            "tls",
            "udp",
        ),
        (
            format!("turns://{tls_addr}?transport=tcp"),
            TurnPeerTransport::Tcp,
            "tls",
            "tcp",
        ),
    ];

    for (server, peer_transport, expected_transport, expected_peer) in cases {
        let report = timeout(
            Duration::from_secs(10),
            commands::turn::execute_with_tls(
                TurnArgs {
                    server,
                    username: "alice".into(),
                    password: "secret".into(),
                    peer_transport,
                    peer: None,
                    bind: "127.0.0.1:0".parse().unwrap(),
                    count: 3,
                    payload_bytes: 48,
                    timeout: Duration::from_secs(5),
                },
                ca_tls.clone(),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(report.transport, expected_transport);
        assert_eq!(report.peer_transport, expected_peer);
        assert_eq!(report.packets_sent, 3);
        assert_eq!(report.packets_received, 3);
        assert_eq!(report.release, "confirmed");
        assert!(!dtls_task.is_finished() && !tls_task.is_finished());
    }

    stop.cancel();
    dtls_task.await.unwrap().unwrap();
    tls_task.await.unwrap().unwrap();
}

#[tokio::test]
async fn e2e_mp4_input_push_and_pipe() {
    use std::num::NonZeroU32;

    use bytes::Bytes;
    use codec_h264::{
        avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
        nalu::NalUnit,
        pps::Pps,
        sps::{Sps, chroma_format_idc::ChromaFormatIdc},
    };
    use codec_opus::{dops::OpusSpecificBox, head::OpusHead};
    use mp4_formats::{
        boxes::{
            AudioSampleEntryHeader, AvcSampleEntryKind, ChunkOffsetBox, FileTypeBox, HandlerBox,
            MediaBox, MediaHeaderBox, MediaInformationBox, MovieBox, MovieHeaderBox,
            SampleDescriptionBox, SampleEntry, SampleSizeBox, SampleSizeMode, SampleTableBox,
            SampleToChunkBox, StscEntry, SttsEntry, SyncSampleBox, TimeToSampleBox, TrackBox,
            TrackHeaderBox, VisualSampleEntryHeader, VisualSampleExtensions,
        },
        fourcc::FourCC,
        header::{FullBoxHeader, encode_box, encode_raw_box},
    };
    use wire_codec::{WireDecode, WireEncode};

    let sps_bytes: &[u8] = &[
        0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x01, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10,
        0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0x99, 0x60,
    ];
    let pps_bytes: &[u8] = &[0x68, 0xCB, 0x83, 0xCB, 0x20];
    let idr_bytes: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x10];
    let non_idr_bytes: &[u8] = &[0x41, 0x9A, 0x24, 0x6C];

    let wrap_nalu = |raw: &[u8]| -> Vec<u8> {
        let mut v = Vec::with_capacity(4 + raw.len());
        v.extend_from_slice(&(raw.len() as u32).to_be_bytes());
        v.extend_from_slice(raw);
        v
    };

    let sps =
        Sps::try_from(&NalUnit::decode_exact(Bytes::from_static(sps_bytes)).unwrap()).unwrap();
    let pps = Pps::try_from((
        ChromaFormatIdc::Chroma420,
        &NalUnit::decode_exact(Bytes::from_static(pps_bytes)).unwrap(),
    ))
    .unwrap();
    let avcc = AvcDecoderConfigurationRecord::try_from((&sps, &pps))
        .unwrap()
        .encode_to_bytes()
        .unwrap();
    let dops =
        OpusSpecificBox::from(&OpusHead::with_channels_and_sample_rate(2, 48_000, 312).unwrap())
            .encode_to_bytes()
            .unwrap();

    // 10 video samples + 15 opus audio samples (~330ms clip)
    let mut v_samples = Vec::with_capacity(10);
    let mut v_sizes = Vec::with_capacity(10);
    for i in 0..10 {
        let s = wrap_nalu(if i == 0 { idr_bytes } else { non_idr_bytes });
        v_sizes.push(s.len() as u32);
        v_samples.push(s);
    }
    let a_pkt = vec![0xF8u8, 0xFF, 0xFE, 0x01];
    let a_sizes = vec![a_pkt.len() as u32; 15];

    let ftyp = encode_box(
        FourCC::FTYP,
        &FileTypeBox {
            major_brand: FourCC::ISOM,
            minor_version: 512,
            compatible_brands: vec![FourCC::ISOM, FourCC::MP41],
        },
    )
    .unwrap();

    let mut mdat_payload = Vec::new();
    let v_chunk_off = (ftyp.len() + 8) as u64;
    for s in &v_samples {
        mdat_payload.extend_from_slice(s);
    }
    let a_chunk_off = (ftyp.len() + 8 + mdat_payload.len()) as u64;
    for _ in 0..15 {
        mdat_payload.extend_from_slice(&a_pkt);
    }
    let mdat = encode_raw_box(FourCC::MDAT, &mdat_payload).unwrap();

    let moov = encode_box(
        FourCC::MOOV,
        &MovieBox {
            mvhd: MovieHeaderBox {
                timescale: NonZeroU32::new(1000).unwrap(),
                duration: 333,
                next_track_id: 3,
                ..Default::default()
            },
            tracks: vec![
                TrackBox {
                    tkhd: TrackHeaderBox::default_video(1, 256, 144, 333),
                    tref: None,
                    trgr: None,
                    edts: None,
                    mdia: MediaBox {
                        mdhd: MediaHeaderBox {
                            timescale: NonZeroU32::new(30_000).unwrap(),
                            duration: 10_000,
                            ..Default::default()
                        },
                        hdlr: HandlerBox::video("Video"),
                        minf: MediaInformationBox {
                            media_header: None,
                            dinf: None,
                            stbl: SampleTableBox {
                                stsd: SampleDescriptionBox {
                                    full_header: FullBoxHeader::new(0, 0),
                                    entries: vec![SampleEntry::Avc {
                                        kind: AvcSampleEntryKind::Avc1,
                                        visual: VisualSampleEntryHeader::new(256, 144),
                                        avcc,
                                        pasp: None,
                                        btrt: None,
                                        visual_ext: VisualSampleExtensions::default(),
                                    }],
                                },
                                stts: TimeToSampleBox {
                                    full_header: FullBoxHeader::new(0, 0),
                                    entries: vec![SttsEntry {
                                        sample_count: 10,
                                        sample_delta: 1000,
                                    }],
                                },
                                ctts: None,
                                stsc: SampleToChunkBox {
                                    full_header: FullBoxHeader::new(0, 0),
                                    entries: vec![StscEntry {
                                        first_chunk: NonZeroU32::new(1).unwrap(),
                                        samples_per_chunk: 10,
                                        sample_description_index: NonZeroU32::new(1).unwrap(),
                                    }],
                                },
                                stsz: SampleSizeBox {
                                    full_header: FullBoxHeader::new(0, 0),
                                    mode: SampleSizeMode::Variable(v_sizes),
                                },
                                stco: ChunkOffsetBox {
                                    full_header: FullBoxHeader::new(0, 0),
                                    offsets: vec![v_chunk_off],
                                },
                                stss: Some(SyncSampleBox {
                                    full_header: FullBoxHeader::new(0, 0),
                                    sample_numbers: vec![NonZeroU32::new(1).unwrap()],
                                }),
                                sdtp: None,
                                sbgp: Vec::new(),
                                sgpd: Vec::new(),
                                saiz: Vec::new(),
                                saio: Vec::new(),
                                senc: None,
                            },
                        },
                    },
                    udta: None,
                    meta: None,
                },
                TrackBox {
                    tkhd: TrackHeaderBox::default_audio(2, 300),
                    tref: None,
                    trgr: None,
                    edts: None,
                    mdia: MediaBox {
                        mdhd: MediaHeaderBox {
                            timescale: NonZeroU32::new(48_000).unwrap(),
                            duration: 14_400,
                            ..Default::default()
                        },
                        hdlr: HandlerBox::audio("Audio"),
                        minf: MediaInformationBox {
                            media_header: None,
                            dinf: None,
                            stbl: SampleTableBox {
                                stsd: SampleDescriptionBox {
                                    full_header: FullBoxHeader::new(0, 0),
                                    entries: vec![SampleEntry::Opus {
                                        audio: AudioSampleEntryHeader::new(2, 48_000),
                                        dops,
                                        btrt: None,
                                        chnl: None,
                                    }],
                                },
                                stts: TimeToSampleBox {
                                    full_header: FullBoxHeader::new(0, 0),
                                    entries: vec![SttsEntry {
                                        sample_count: 15,
                                        sample_delta: 960,
                                    }],
                                },
                                ctts: None,
                                stsc: SampleToChunkBox {
                                    full_header: FullBoxHeader::new(0, 0),
                                    entries: vec![StscEntry {
                                        first_chunk: NonZeroU32::new(1).unwrap(),
                                        samples_per_chunk: 15,
                                        sample_description_index: NonZeroU32::new(1).unwrap(),
                                    }],
                                },
                                stsz: SampleSizeBox {
                                    full_header: FullBoxHeader::new(0, 0),
                                    mode: SampleSizeMode::Variable(a_sizes),
                                },
                                stco: ChunkOffsetBox {
                                    full_header: FullBoxHeader::new(0, 0),
                                    offsets: vec![a_chunk_off],
                                },
                                stss: None,
                                sdtp: None,
                                sbgp: Vec::new(),
                                sgpd: Vec::new(),
                                saiz: Vec::new(),
                                saio: Vec::new(),
                                senc: None,
                            },
                        },
                    },
                    udta: None,
                    meta: None,
                },
            ],
            mvex: None,
            udta: None,
            meta: None,
            pssh: Vec::new(),
        },
    )
    .unwrap();

    let dir = tempfile::tempdir().unwrap();
    let mp4_path = dir.path().join("input_test.mp4");
    let flv_out = dir.path().join("from_mp4.flv");
    {
        let mut raw_mp4 = Vec::new();
        raw_mp4.extend_from_slice(&ftyp);
        raw_mp4.extend_from_slice(&mdat);
        raw_mp4.extend_from_slice(&moov);
        std::fs::write(&mp4_path, &raw_mp4).unwrap();
    }

    // 1. Test `pipe -i <file.mp4> -o <file.flv> --pace asap`
    let pipe_rep = commands::pipe::execute(
        GlobalOpts::default(),
        PipeArgs {
            input: mp4_path.display().to_string(),
            outputs: vec![flv_out.display().to_string()],
            in_format: None,
            out_format: None,
            in_protocol: None,
            out_protocol: None,
            ivf_pts_as_dts: None,
            input_rate: None,
            loop_input: false,
            pace: PaceMode::Asap,
            video_track: None,
            audio_track: None,
            flv_mode: FlvOutputMode::Enhanced,
            duration: None,
            max_frames: None,
            synthetic: SyntheticArgs::default(),
            rtsp_transport: RtspTransportMode::Tcp,
            whep_mode: WhepModeChoice::ClientOffer,
            ice_policy: IcePolicyChoice::UdpAndTcp,
            ice_servers: Vec::new(),
            moq_underlay: MoqUnderlayChoice::Auto,
            moq_publish_mode: yam_client::cli::MoqPublishModeChoice::Publish,
        },
    )
    .await
    .unwrap();
    assert_eq!(pipe_rep.source.kind, "mp4");
    assert_eq!(pipe_rep.frames_forwarded, 25);
    assert!(std::fs::metadata(&flv_out).unwrap().len() > 100);

    // 2. Test `push --source mp4 -i <file.mp4> --loop` into yam_server + HTTP-FLV pull
    let srv = TestServer::start().await;
    let push_url = format!("rtmp://127.0.0.1:{}/live/e2e_mp4_push", srv.rtmp_port);
    let push_handle = tokio::spawn(commands::push::execute(
        GlobalOpts::default(),
        PushArgs {
            target: push_url,
            protocol: None,
            source: PushSourceKind::Mp4,
            input: Some(mp4_path.display().to_string()),
            ivf_pts_as_dts: None,
            input_rate: None,
            loop_input: true,
            pace: PaceMode::Realtime,
            video_track: None,
            audio_track: None,
            duration: Some(Duration::from_secs(4)),
            synthetic: SyntheticArgs::default(),
            rtsp_transport: RtspTransportMode::Tcp,
            ice_policy: IcePolicyChoice::UdpAndTcp,
            ice_servers: Vec::new(),
            ice_restart_after: None,
            ice_restart_rebind: false,
            moq_underlay: MoqUnderlayChoice::Auto,
            moq_publish_mode: yam_client::cli::MoqPublishModeChoice::Publish,
        },
    ));

    srv.wait_stream_active("e2e_mp4_push").await;

    let pull_url = format!(
        "http://127.0.0.1:{}/live_stream/v1/live/e2e_mp4_push.flv?flv=enhanced",
        srv.http_port
    );
    let pull_rep = timeout(
        Duration::from_secs(8),
        commands::pull::execute(
            GlobalOpts::default(),
            PullArgs {
                source: pull_url,
                protocol: Some(ProtocolChoice::Httpflv),
                output: None,
                out_format: None,
                flv_mode: FlvOutputMode::Enhanced,
                discard: false,
                duration: Some(Duration::from_millis(1200)),
                max_frames: None,
                timeout: None,
                assertions: PullAssertions {
                    expect_video: Some(VideoCodecExpect::H264),
                    expect_audio: Some(AudioCodecExpect::Opus),
                    min_video_frames: Some(5),
                    min_audio_frames: Some(5),
                    max_ttff_ms: Some(3000),
                    check_monotonic_pts: false,
                },
                rtsp_transport: RtspTransportMode::Tcp,
                whep_mode: WhepModeChoice::ClientOffer,
                ice_policy: IcePolicyChoice::UdpAndTcp,
                ice_servers: Vec::new(),
                layer: None,
                switch_layer_after: Vec::new(),
                auto_layer_after: None,
                request_keyframe_after: None,
                ice_restart_after: None,
                ice_restart_rebind: false,
                moq_underlay: MoqUnderlayChoice::Auto,
                moq: Default::default(),
            },
        ),
    )
    .await
    .unwrap()
    .unwrap();

    let stats = pull_rep.sinks[0].stats.as_ref().unwrap();
    assert_eq!(stats.video_codec.as_deref(), Some("H264"));
    assert_eq!(stats.audio_codec.as_deref(), Some("OPUS"));
    assert!(stats.video_frames >= 5);
    assert!(stats.audio_frames >= 5);

    let push_rep = push_handle.await.unwrap().unwrap();
    assert_eq!(push_rep.source.kind, "mp4");
    assert!(push_rep.frames_forwarded >= 25);

    srv.shutdown().await;
}

#[tokio::test]
async fn e2e_fmp4_input_push_and_pipe() {
    use mp4_formats::{
        boxes::{
            AudioSampleEntryHeader, AvcSampleEntryKind, ChunkOffsetBox, FileTypeBox, HandlerBox,
            MediaBox, MediaHeaderBox, MediaInformationBox, MovieBox, MovieExtendsBox,
            MovieExtendsHeaderBox, MovieFragmentBox, MovieFragmentHeaderBox, MovieHeaderBox,
            SampleDescriptionBox, SampleEntry, SampleFlags, SampleSizeBox, SampleSizeMode,
            SampleTableBox, SampleToChunkBox, TfhdFlags, TimeToSampleBox, TrackBox,
            TrackExtendsBox, TrackFragmentBox, TrackFragmentDecodeTimeBox, TrackFragmentHeaderBox,
            TrackHeaderBox, TrackRunBox, TrunFlags, TrunSample, VisualSampleEntryHeader,
            VisualSampleExtensions,
        },
        fourcc::FourCC,
        header::{FullBoxHeader, encode_box, encode_raw_box},
    };
    use std::num::NonZeroU32;

    use bytes::Bytes;
    use codec_h264::{
        avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
        nalu::NalUnit,
        pps::Pps,
        sps::{Sps, chroma_format_idc::ChromaFormatIdc},
    };
    use codec_opus::{dops::OpusSpecificBox, head::OpusHead};
    use wire_codec::{WireDecode, WireEncode};

    let sps_bytes: &[u8] = &[
        0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x01, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10,
        0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0x99, 0x60,
    ];
    let pps_bytes: &[u8] = &[0x68, 0xCB, 0x83, 0xCB, 0x20];
    let sps =
        Sps::try_from(&NalUnit::decode_exact(Bytes::from_static(sps_bytes)).unwrap()).unwrap();
    let pps = Pps::try_from((
        ChromaFormatIdc::Chroma420,
        &NalUnit::decode_exact(Bytes::from_static(pps_bytes)).unwrap(),
    ))
    .unwrap();
    let avcc = AvcDecoderConfigurationRecord::try_from((&sps, &pps))
        .unwrap()
        .encode_to_bytes()
        .unwrap();

    let dops =
        OpusSpecificBox::from(&OpusHead::with_channels_and_sample_rate(2, 48_000, 312).unwrap())
            .encode_to_bytes()
            .unwrap();

    let empty_stbl = |entry: SampleEntry| SampleTableBox {
        stsd: SampleDescriptionBox {
            full_header: FullBoxHeader::new(0, 0),
            entries: vec![entry],
        },
        stts: TimeToSampleBox {
            full_header: FullBoxHeader::new(0, 0),
            entries: Vec::new(),
        },
        ctts: None,
        stsc: SampleToChunkBox {
            full_header: FullBoxHeader::new(0, 0),
            entries: Vec::new(),
        },
        stsz: SampleSizeBox {
            full_header: FullBoxHeader::new(0, 0),
            mode: SampleSizeMode::Variable(Vec::new()),
        },
        stco: ChunkOffsetBox {
            full_header: FullBoxHeader::new(0, 0),
            offsets: Vec::new(),
        },
        stss: None,
        sdtp: None,
        sbgp: Vec::new(),
        sgpd: Vec::new(),
        saiz: Vec::new(),
        saio: Vec::new(),
        senc: None,
    };

    let ftyp = encode_box(
        FourCC::FTYP,
        &FileTypeBox {
            major_brand: FourCC::ISO5,
            minor_version: 512,
            compatible_brands: vec![FourCC::ISO5, FourCC::CMFC],
        },
    )
    .unwrap();
    let moov = encode_box(
        FourCC::MOOV,
        &MovieBox {
            mvhd: MovieHeaderBox {
                timescale: NonZeroU32::new(1000).unwrap(),
                duration: 0,
                next_track_id: 3,
                ..Default::default()
            },
            tracks: vec![
                TrackBox {
                    tkhd: TrackHeaderBox::default_video(1, 256, 144, 0),
                    tref: None,
                    trgr: None,
                    edts: None,
                    mdia: MediaBox {
                        mdhd: MediaHeaderBox {
                            timescale: NonZeroU32::new(90_000).unwrap(),
                            duration: 0,
                            ..Default::default()
                        },
                        hdlr: HandlerBox::video("Video"),
                        minf: MediaInformationBox {
                            media_header: None,
                            dinf: None,
                            stbl: empty_stbl(SampleEntry::Avc {
                                kind: AvcSampleEntryKind::Avc1,
                                visual: VisualSampleEntryHeader::new(256, 144),
                                avcc,
                                pasp: None,
                                btrt: None,
                                visual_ext: VisualSampleExtensions::default(),
                            }),
                        },
                    },
                    udta: None,
                    meta: None,
                },
                TrackBox {
                    tkhd: TrackHeaderBox::default_audio(2, 0),
                    tref: None,
                    trgr: None,
                    edts: None,
                    mdia: MediaBox {
                        mdhd: MediaHeaderBox {
                            timescale: NonZeroU32::new(48_000).unwrap(),
                            duration: 0,
                            ..Default::default()
                        },
                        hdlr: HandlerBox::audio("Sound"),
                        minf: MediaInformationBox {
                            media_header: None,
                            dinf: None,
                            stbl: empty_stbl(SampleEntry::Opus {
                                audio: AudioSampleEntryHeader::new(2, 48_000),
                                dops,
                                btrt: None,
                                chnl: None,
                            }),
                        },
                    },
                    udta: None,
                    meta: None,
                },
            ],
            mvex: Some(MovieExtendsBox {
                mehd: Some(MovieExtendsHeaderBox {
                    full_header: FullBoxHeader::new(0, 0),
                    fragment_duration: 1000,
                }),
                trexs: vec![
                    TrackExtendsBox {
                        full_header: FullBoxHeader::new(0, 0),
                        track_id: 1,
                        default_sample_description_index: 1,
                        default_sample_duration: 3000,
                        default_sample_size: 0,
                        default_sample_flags: SampleFlags::non_sync(),
                    },
                    TrackExtendsBox {
                        full_header: FullBoxHeader::new(0, 0),
                        track_id: 2,
                        default_sample_description_index: 1,
                        default_sample_duration: 960,
                        default_sample_size: 0,
                        default_sample_flags: SampleFlags::keyframe(),
                    },
                ],
                leva: None,
                treps: Vec::new(),
            }),
            udta: None,
            meta: None,
            pssh: Vec::new(),
        },
    )
    .unwrap();

    let idr_nalu = [0x65u8, 0x88, 0x84, 0x00, 0x10];
    let p_nalu = [0x41u8, 0x9A, 0x24, 0x6C];
    let mut idr_sample = Vec::new();
    idr_sample.extend_from_slice(&(idr_nalu.len() as u32).to_be_bytes());
    idr_sample.extend_from_slice(&idr_nalu);
    let mut p_sample = Vec::new();
    p_sample.extend_from_slice(&(p_nalu.len() as u32).to_be_bytes());
    p_sample.extend_from_slice(&p_nalu);
    let opus_sample = vec![0xFCu8, 0x01, 0x02];

    let build_frag = |seq: u32, v_base_dts: u64, a_base_dts: u64| {
        let mut mdat_payload = Vec::new();
        for _ in 0..2 {
            mdat_payload.extend_from_slice(&idr_sample);
        }
        for _ in 0..3 {
            mdat_payload.extend_from_slice(&p_sample);
        }
        for _ in 0..5 {
            mdat_payload.extend_from_slice(&opus_sample);
        }
        let v_total = idr_sample.len() * 2 + p_sample.len() * 3;
        let v_trun_samples = vec![
            TrunSample {
                duration: None,
                size: Some(idr_sample.len() as u32),
                flags: Some(SampleFlags::keyframe()),
                composition_time_offset: None,
            },
            TrunSample {
                duration: None,
                size: Some(idr_sample.len() as u32),
                flags: Some(SampleFlags::keyframe()),
                composition_time_offset: None,
            },
            TrunSample {
                duration: None,
                size: Some(p_sample.len() as u32),
                flags: Some(SampleFlags::non_sync()),
                composition_time_offset: None,
            },
            TrunSample {
                duration: None,
                size: Some(p_sample.len() as u32),
                flags: Some(SampleFlags::non_sync()),
                composition_time_offset: None,
            },
            TrunSample {
                duration: None,
                size: Some(p_sample.len() as u32),
                flags: Some(SampleFlags::non_sync()),
                composition_time_offset: None,
            },
        ];
        let a_trun_samples = vec![
            TrunSample {
                duration: None,
                size: Some(opus_sample.len() as u32),
                flags: None,
                composition_time_offset: None,
            };
            5
        ];

        let mk_moof = |v_off: i32, a_off: i32| {
            encode_box(
                FourCC::MOOF,
                &MovieFragmentBox {
                    mfhd: MovieFragmentHeaderBox {
                        full_header: FullBoxHeader::new(0, 0),
                        sequence_number: seq,
                    },
                    pssh: Vec::new(),
                    trafs: vec![
                        TrackFragmentBox {
                            tfhd: TrackFragmentHeaderBox {
                                full_header: FullBoxHeader::new(0, TfhdFlags::DEFAULT_BASE_IS_MOOF),
                                track_id: 1,
                                base_data_offset: None,
                                sample_description_index: None,
                                default_sample_duration: None,
                                default_sample_size: None,
                                default_sample_flags: None,
                            },
                            tfdt: Some(TrackFragmentDecodeTimeBox {
                                full_header: FullBoxHeader::new(0, 0),
                                base_media_decode_time: v_base_dts,
                            }),
                            truns: vec![TrackRunBox {
                                full_header: FullBoxHeader::new(
                                    0,
                                    TrunFlags::DATA_OFFSET_PRESENT
                                        | TrunFlags::SAMPLE_SIZE_PRESENT
                                        | TrunFlags::SAMPLE_FLAGS_PRESENT,
                                ),
                                sample_count: v_trun_samples.len() as u32,
                                data_offset: Some(v_off),
                                first_sample_flags: None,
                                samples: v_trun_samples.clone(),
                            }],
                            sdtp: None,
                            sbgp: Vec::new(),
                            sgpd: Vec::new(),
                            saiz: Vec::new(),
                            saio: Vec::new(),
                            senc: None,
                        },
                        TrackFragmentBox {
                            tfhd: TrackFragmentHeaderBox {
                                full_header: FullBoxHeader::new(0, TfhdFlags::DEFAULT_BASE_IS_MOOF),
                                track_id: 2,
                                base_data_offset: None,
                                sample_description_index: None,
                                default_sample_duration: None,
                                default_sample_size: None,
                                default_sample_flags: None,
                            },
                            tfdt: Some(TrackFragmentDecodeTimeBox {
                                full_header: FullBoxHeader::new(0, 0),
                                base_media_decode_time: a_base_dts,
                            }),
                            truns: vec![TrackRunBox {
                                full_header: FullBoxHeader::new(
                                    0,
                                    TrunFlags::DATA_OFFSET_PRESENT | TrunFlags::SAMPLE_SIZE_PRESENT,
                                ),
                                sample_count: a_trun_samples.len() as u32,
                                data_offset: Some(a_off),
                                first_sample_flags: None,
                                samples: a_trun_samples.clone(),
                            }],
                            sdtp: None,
                            sbgp: Vec::new(),
                            sgpd: Vec::new(),
                            saiz: Vec::new(),
                            saio: Vec::new(),
                            senc: None,
                        },
                    ],
                },
            )
            .unwrap()
        };
        let dummy = mk_moof(0, 0);
        let v_off = (dummy.len() + 8) as i32;
        let a_off = v_off + v_total as i32;
        let moof = mk_moof(v_off, a_off);
        let mdat = encode_raw_box(FourCC::MDAT, &mdat_payload).unwrap();
        let mut out = Vec::with_capacity(moof.len() + mdat.len());
        out.extend_from_slice(&moof);
        out.extend_from_slice(&mdat);
        out
    };

    let dir = tempfile::tempdir().unwrap();
    let fmp4_path = dir.path().join("input_fmp4.mp4");
    let flv_out = dir.path().join("from_fmp4.flv");
    {
        let mut raw = Vec::new();
        raw.extend_from_slice(&ftyp);
        raw.extend_from_slice(&moov);
        raw.extend_from_slice(&build_frag(1, 0, 0));
        raw.extend_from_slice(&build_frag(2, 15_000, 4_800));
        std::fs::write(&fmp4_path, raw).unwrap();
    }

    // 1. Test `pipe -i <fmp4> -o <out.flv> --pace asap`
    let pipe_rep = commands::pipe::execute(
        GlobalOpts::default(),
        PipeArgs {
            input: fmp4_path.display().to_string(),
            outputs: vec![flv_out.display().to_string()],
            in_format: None,
            out_format: None,
            in_protocol: None,
            out_protocol: None,
            ivf_pts_as_dts: None,
            input_rate: None,
            loop_input: false,
            pace: PaceMode::Asap,
            video_track: None,
            audio_track: None,
            flv_mode: FlvOutputMode::Enhanced,
            duration: None,
            max_frames: None,
            synthetic: SyntheticArgs::default(),
            rtsp_transport: RtspTransportMode::Tcp,
            whep_mode: WhepModeChoice::ClientOffer,
            ice_policy: IcePolicyChoice::UdpAndTcp,
            ice_servers: Vec::new(),
            moq_underlay: MoqUnderlayChoice::Auto,
            moq_publish_mode: yam_client::cli::MoqPublishModeChoice::Publish,
        },
    )
    .await
    .unwrap();
    assert_eq!(pipe_rep.source.kind, "mp4");
    assert_eq!(pipe_rep.frames_forwarded, 20);
    assert_eq!(
        pipe_rep.source.detail.as_ref().unwrap()["is_fragmented"],
        serde_json::json!(true)
    );
    assert!(std::fs::metadata(&flv_out).unwrap().len() > 100);

    // 2. Test `push --source mp4 -i <fmp4> --loop` into yam_server + HTTP-FLV pull
    let srv = TestServer::start().await;
    let push_url = format!("rtmp://127.0.0.1:{}/live/e2e_fmp4_push", srv.rtmp_port);
    let push_handle = tokio::spawn(commands::push::execute(
        GlobalOpts::default(),
        PushArgs {
            target: push_url,
            protocol: None,
            source: PushSourceKind::Mp4,
            input: Some(fmp4_path.display().to_string()),
            ivf_pts_as_dts: None,
            input_rate: None,
            loop_input: true,
            pace: PaceMode::Realtime,
            video_track: None,
            audio_track: None,
            duration: Some(Duration::from_secs(3)),
            synthetic: SyntheticArgs::default(),
            rtsp_transport: RtspTransportMode::Tcp,
            ice_policy: IcePolicyChoice::UdpAndTcp,
            ice_servers: Vec::new(),
            ice_restart_after: None,
            ice_restart_rebind: false,
            moq_underlay: MoqUnderlayChoice::Auto,
            moq_publish_mode: yam_client::cli::MoqPublishModeChoice::Publish,
        },
    ));

    srv.wait_stream_active("e2e_fmp4_push").await;

    let pull_url = format!(
        "http://127.0.0.1:{}/live_stream/v1/live/e2e_fmp4_push.flv?flv=enhanced",
        srv.http_port
    );
    let pull_rep = timeout(
        Duration::from_secs(8),
        commands::pull::execute(
            GlobalOpts::default(),
            PullArgs {
                source: pull_url,
                protocol: Some(ProtocolChoice::Httpflv),
                output: None,
                out_format: None,
                flv_mode: FlvOutputMode::Enhanced,
                discard: false,
                duration: Some(Duration::from_millis(1200)),
                max_frames: None,
                timeout: None,
                assertions: PullAssertions {
                    expect_video: Some(VideoCodecExpect::H264),
                    expect_audio: Some(AudioCodecExpect::Opus),
                    min_video_frames: Some(5),
                    min_audio_frames: Some(5),
                    max_ttff_ms: Some(3000),
                    check_monotonic_pts: false,
                },
                rtsp_transport: RtspTransportMode::Tcp,
                whep_mode: WhepModeChoice::ClientOffer,
                ice_policy: IcePolicyChoice::UdpAndTcp,
                ice_servers: Vec::new(),
                layer: None,
                switch_layer_after: Vec::new(),
                auto_layer_after: None,
                request_keyframe_after: None,
                ice_restart_after: None,
                ice_restart_rebind: false,
                moq_underlay: MoqUnderlayChoice::Auto,
                moq: Default::default(),
            },
        ),
    )
    .await
    .unwrap()
    .unwrap();

    let stats = pull_rep.sinks[0].stats.as_ref().unwrap();
    assert_eq!(stats.video_codec.as_deref(), Some("H264"));
    assert_eq!(stats.audio_codec.as_deref(), Some("OPUS"));
    assert!(stats.video_frames >= 5);
    assert!(stats.audio_frames >= 5);

    let push_rep = push_handle.await.unwrap().unwrap();
    assert_eq!(push_rep.source.kind, "mp4");
    assert!(push_rep.frames_forwarded >= 20);

    srv.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_pull_and_pipe_output_mp4_and_fmp4() {
    let dir = tempfile::tempdir().unwrap();
    let pipe_mp4 = dir.path().join("pipe_out.mp4");
    let pipe_m4s = dir.path().join("pipe_out.m4s");

    // 1. Offline pipe from synthetic -> simultaneous standard MP4 + fragmented MP4 outputs.
    let pipe_rep = commands::pipe::execute(
        GlobalOpts::default(),
        PipeArgs {
            input: "synthetic".into(),
            outputs: vec![
                pipe_mp4.display().to_string(),
                pipe_m4s.display().to_string(),
            ],
            in_format: None,
            out_format: None,
            in_protocol: None,
            out_protocol: None,
            ivf_pts_as_dts: None,
            input_rate: None,
            loop_input: false,
            pace: PaceMode::Realtime,
            video_track: None,
            audio_track: None,
            flv_mode: FlvOutputMode::Enhanced,
            duration: Some(Duration::from_millis(1500)),
            max_frames: None,
            synthetic: SyntheticArgs::default(),
            rtsp_transport: RtspTransportMode::Tcp,
            whep_mode: WhepModeChoice::ClientOffer,
            ice_policy: IcePolicyChoice::UdpAndTcp,
            ice_servers: Vec::new(),
            moq_underlay: MoqUnderlayChoice::Auto,
            moq_publish_mode: yam_client::cli::MoqPublishModeChoice::Publish,
        },
    )
    .await
    .unwrap();
    assert_eq!(pipe_rep.sinks.len(), 2);
    assert_eq!(pipe_rep.sinks[0].kind, "mp4-file");
    assert_eq!(pipe_rep.sinks[1].kind, "fmp4-file");

    for (path, expect_fragmented) in [(&pipe_mp4, false), (&pipe_m4s, true)] {
        let file = std::fs::File::open(path).unwrap();
        let mut demux = mp4_adapter::demux::Mp4Demuxer::open(
            file,
            mp4_adapter::demux::Mp4DemuxConfig::default(),
        )
        .unwrap();
        assert_eq!(demux.file_info().is_fragmented, expect_fragmented);
        let mut video = 0usize;
        let mut audio = 0usize;
        while let Some(frame) = demux.next_frame().unwrap() {
            match frame {
                media_core::MediaFrame::Video { .. } => video += 1,
                media_core::MediaFrame::Audio { .. } => audio += 1,
                _ => {}
            }
        }
        assert!(video > 5, "expected video samples in {}", path.display());
        assert!(audio > 5, "expected audio samples in {}", path.display());
    }

    // 2. Live push + pull recording directly to `.mp4`.
    let srv = TestServer::start().await;
    let push_url = format!("rtmp://127.0.0.1:{}/live/e2e_pull_mp4", srv.rtmp_port);
    let push_handle = tokio::spawn(commands::push::execute(
        GlobalOpts::default(),
        PushArgs {
            target: push_url,
            protocol: None,
            source: PushSourceKind::Synthetic,
            input: None,
            ivf_pts_as_dts: None,
            input_rate: None,
            loop_input: false,
            pace: PaceMode::Realtime,
            video_track: None,
            audio_track: None,
            duration: Some(Duration::from_secs(4)),
            synthetic: SyntheticArgs::default(),
            rtsp_transport: RtspTransportMode::Tcp,
            ice_policy: IcePolicyChoice::UdpAndTcp,
            ice_servers: Vec::new(),
            ice_restart_after: None,
            ice_restart_rebind: false,
            moq_underlay: MoqUnderlayChoice::Auto,
            moq_publish_mode: yam_client::cli::MoqPublishModeChoice::Publish,
        },
    ));
    srv.wait_stream_active("e2e_pull_mp4").await;

    let pull_mp4 = dir.path().join("live_pull.mp4");
    let pull_url = format!(
        "http://127.0.0.1:{}/live_stream/v1/live/e2e_pull_mp4.flv?flv=enhanced",
        srv.http_port
    );
    let pull_rep = timeout(
        Duration::from_secs(8),
        commands::pull::execute(
            GlobalOpts::default(),
            PullArgs {
                source: pull_url,
                protocol: Some(ProtocolChoice::Httpflv),
                output: Some(pull_mp4.clone()),
                out_format: None,
                flv_mode: FlvOutputMode::Enhanced,
                discard: false,
                duration: Some(Duration::from_millis(1200)),
                max_frames: None,
                timeout: None,
                assertions: PullAssertions {
                    expect_video: Some(VideoCodecExpect::H264),
                    expect_audio: Some(AudioCodecExpect::Opus),
                    min_video_frames: Some(5),
                    min_audio_frames: Some(5),
                    max_ttff_ms: Some(3000),
                    check_monotonic_pts: false,
                },
                rtsp_transport: RtspTransportMode::Tcp,
                whep_mode: WhepModeChoice::ClientOffer,
                ice_policy: IcePolicyChoice::UdpAndTcp,
                ice_servers: Vec::new(),
                layer: None,
                switch_layer_after: Vec::new(),
                auto_layer_after: None,
                request_keyframe_after: None,
                ice_restart_after: None,
                ice_restart_rebind: false,
                moq_underlay: MoqUnderlayChoice::Auto,
                moq: Default::default(),
            },
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(pull_rep.sinks[1].kind, "mp4-file");
    assert!(pull_rep.sinks[1].bytes_sent > 100);

    let file = std::fs::File::open(&pull_mp4).unwrap();
    let mut demux =
        mp4_adapter::demux::Mp4Demuxer::open(file, mp4_adapter::demux::Mp4DemuxConfig::default())
            .unwrap();
    assert!(!demux.file_info().is_fragmented);
    assert!(demux.file_info().total_video_samples >= 5);
    assert!(demux.file_info().total_audio_samples >= 5);
    let mut v_cnt = 0usize;
    while let Some(frame) = demux.next_frame().unwrap() {
        if matches!(frame, media_core::MediaFrame::Video { .. }) {
            v_cnt += 1;
        }
    }
    assert!(v_cnt >= 5);

    let _ = push_handle.await;
    srv.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn short_video_only_av2_files_publish_over_cmaf_before_eof() {
    use clap::Parser;
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        video::{
            VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit,
            reader::parse_to_nal_units,
        },
    };
    use media_core::MediaFrame;
    use mp4_adapter::mux::{Fmp4Muxer, Mp4Muxer};
    use yam_client::cli::{ClientCli, Command};

    let dir = tempfile::tempdir().unwrap();
    let mp4 = dir.path().join("source.mp4");
    let fmp4 = dir.path().join("source.m4s");
    let ivf = include_bytes!("../../analyzer/inputs/tests/svt-av2.ivf");
    let key = parse_to_nal_units(&ivf[44..286], VideoCodecCommon::AV2, None).unwrap();
    let VideoFrameUnit::Av2 { unit } = &key else {
        unreachable!()
    };
    let mut flat = Mp4Muxer::new(std::fs::File::create(&mp4).unwrap());
    let mut fragmented = Fmp4Muxer::new(std::fs::File::create(&fmp4).unwrap(), Default::default());
    let header = MediaFrame::VideoConfig {
        timestamp_nano: 0,
        config: Box::new(VideoConfig::from(unit.config().unwrap().clone())),
        layer_id: None,
    };
    flat.write_frame(&header).unwrap();
    fragmented.write_frame(&header).unwrap();
    // Stay below the default 64-sample startup window and ten-second
    // fragment ceiling. Waiting for audio would publish only at EOF.
    const SAMPLES: u64 = 18;
    for i in 0..SAMPLES {
        let frame = MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AV2,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_ms(i * 100),
            ),
            payload: key.clone(),
        };
        flat.write_frame(&frame).unwrap();
        fragmented.write_frame(&frame).unwrap();
    }
    flat.finish().unwrap();
    fragmented.finish().unwrap();

    let srv = TestServer::start().await;
    let av02 = dir.path().join("source.ivf");
    std::fs::write(&av02, local_ivf::key_sequence(SAMPLES as u32)).unwrap();
    let timed = dir.path().join("timed.ivf");
    std::fs::write(&timed, local_ivf::fractional_keys(SAMPLES as u32)).unwrap();
    for (stream, input) in [
        ("push", mp4),
        ("pipe", fmp4),
        ("ivf", av02),
        ("timed", timed),
    ] {
        let ingest = format!("{}/cmaf/v1/live/{stream}", srv.http_base());
        let input = input.to_str().unwrap();
        let cli = match stream {
            "ivf" | "timed" => ClientCli::try_parse_from([
                "yam_client",
                "push",
                &ingest,
                "--protocol",
                "cmaf",
                "--source",
                "ivf",
                "--input",
                input,
                "--ivf-pts-as-dts",
                if stream == "timed" { "1224" } else { "1" },
            ]),
            "push" => ClientCli::try_parse_from([
                "yam_client",
                "push",
                &ingest,
                "--protocol",
                "cmaf",
                "--source",
                "mp4",
                "--input",
                input,
            ]),
            _ => ClientCli::try_parse_from([
                "yam_client",
                "pipe",
                "-i",
                input,
                "-o",
                &ingest,
                "--out-protocol",
                "cmaf",
            ]),
        }
        .unwrap();
        let publish = async {
            match cli.command {
                Command::Push(args) => commands::push::execute(cli.global, args).await,
                Command::Pipe(args) => commands::pipe::execute(cli.global, args).await,
                _ => unreachable!(),
            }
        };
        let watch = async {
            srv.wait_stream_active(stream).await;
            let url = format!("{}/fmp4/v1/live/{stream}.mp4", srv.http_base());
            let pull = ClientCli::try_parse_from([
                "yam_client",
                "pull",
                &url,
                "--protocol",
                "httpfmp4",
                "--max-frames",
                "2",
            ])
            .unwrap();
            let Command::Pull(play) = pull.command else {
                unreachable!()
            };
            commands::pull::execute(pull.global, *play).await
        };
        let (sent, received) = timeout(Duration::from_secs(10), async {
            tokio::pin!(publish);
            let received = tokio::select! {
                result = watch => result.unwrap(),
                result = &mut publish => {
                    result.unwrap();
                    panic!("AV2 playback must start before the upload ends");
                }
            };
            (publish.await.unwrap(), received)
        })
        .await
        .unwrap();
        let source = sent.source.detail.unwrap();
        assert_eq!(source["video_codec"], "AV2");
        if matches!(stream, "ivf" | "timed") {
            assert_eq!(source["ivf_pts_as_dts"], true);
        } else {
            assert_eq!(source["is_fragmented"], stream == "pipe");
        }
        assert!(source["audio_track_id"].is_null());
        let upload = &sent.sinks[0];
        assert_eq!(upload.kind, "cmaf-push");
        assert_eq!(upload.frames_consumed, SAMPLES);
        assert_eq!(upload.detail.as_ref().unwrap()["status"], 200);
        let stats = received.sinks[0].stats.as_ref().unwrap();
        assert_eq!(stats.video_codec.as_deref(), Some("AV2"));
        assert_eq!((stats.video_frames, stats.video_keyframes), (2, 2));
        assert_eq!(stats.audio_frames, 0);
    }
    srv.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_cmaf_ingest_and_httpfmp4_pull_cross_protocol() {
    let srv = TestServer::start().await;
    let dir = tempfile::tempdir().unwrap();

    // 1. CMAF HTTP ingest -> simultaneous HTTP-fMP4 + HTTP-FLV egress.
    let cmaf_url = format!("{}/cmaf/v1/live/e2e_cmaf", srv.http_base());
    let cmaf_push = tokio::spawn(commands::push::execute(
        GlobalOpts::default(),
        PushArgs {
            target: cmaf_url,
            protocol: Some(yam_client::cli::ProtocolChoice::Cmaf),
            source: PushSourceKind::Synthetic,
            input: None,
            ivf_pts_as_dts: None,
            input_rate: None,
            loop_input: false,
            pace: PaceMode::Realtime,
            video_track: None,
            audio_track: None,
            duration: Some(Duration::from_secs(5)),
            synthetic: SyntheticArgs::default(),
            rtsp_transport: RtspTransportMode::Tcp,
            ice_policy: IcePolicyChoice::UdpAndTcp,
            ice_servers: Vec::new(),
            ice_restart_after: None,
            ice_restart_rebind: false,
            moq_underlay: MoqUnderlayChoice::Auto,
            moq_publish_mode: yam_client::cli::MoqPublishModeChoice::Publish,
        },
    ));
    srv.wait_stream_active("e2e_cmaf").await;

    let fmp4_pull_url = format!("{}/fmp4/v1/live/e2e_cmaf.mp4", srv.http_base());
    let flv_pull_url = format!(
        "{}/live_stream/v1/live/e2e_cmaf.flv?flv=enhanced",
        srv.http_base()
    );
    let fmp4_fut = commands::pull::execute(
        GlobalOpts::default(),
        PullArgs {
            source: fmp4_pull_url,
            protocol: Some(yam_client::cli::ProtocolChoice::Httpfmp4),
            output: None,
            out_format: None,
            flv_mode: FlvOutputMode::Enhanced,
            discard: true,
            duration: Some(Duration::from_millis(1800)),
            max_frames: None,
            timeout: None,
            assertions: PullAssertions {
                expect_video: Some(VideoCodecExpect::H264),
                expect_audio: Some(AudioCodecExpect::Opus),
                min_video_frames: Some(5),
                min_audio_frames: Some(5),
                max_ttff_ms: Some(3000),
                check_monotonic_pts: false,
            },
            rtsp_transport: RtspTransportMode::Tcp,
            whep_mode: WhepModeChoice::ClientOffer,
            ice_policy: IcePolicyChoice::UdpAndTcp,
            ice_servers: Vec::new(),
            layer: None,
            switch_layer_after: Vec::new(),
            auto_layer_after: None,
            request_keyframe_after: None,
            ice_restart_after: None,
            ice_restart_rebind: false,
            moq_underlay: MoqUnderlayChoice::Auto,
            moq: Default::default(),
        },
    );
    let flv_fut = commands::pull::execute(
        GlobalOpts::default(),
        PullArgs {
            source: flv_pull_url,
            protocol: Some(yam_client::cli::ProtocolChoice::Httpflv),
            output: None,
            out_format: None,
            flv_mode: FlvOutputMode::Enhanced,
            discard: true,
            duration: Some(Duration::from_millis(1800)),
            max_frames: None,
            timeout: None,
            assertions: PullAssertions {
                expect_video: Some(VideoCodecExpect::H264),
                expect_audio: Some(AudioCodecExpect::Opus),
                min_video_frames: Some(5),
                min_audio_frames: Some(5),
                max_ttff_ms: Some(3000),
                check_monotonic_pts: false,
            },
            rtsp_transport: RtspTransportMode::Tcp,
            whep_mode: WhepModeChoice::ClientOffer,
            ice_policy: IcePolicyChoice::UdpAndTcp,
            ice_servers: Vec::new(),
            layer: None,
            switch_layer_after: Vec::new(),
            auto_layer_after: None,
            request_keyframe_after: None,
            ice_restart_after: None,
            ice_restart_rebind: false,
            moq_underlay: MoqUnderlayChoice::Auto,
            moq: Default::default(),
        },
    );
    let (fmp4_rep, flv_rep) = timeout(Duration::from_secs(10), async {
        tokio::join!(fmp4_fut, flv_fut)
    })
    .await
    .unwrap();
    let fmp4_rep = fmp4_rep.unwrap();
    let flv_rep = flv_rep.unwrap();
    assert_eq!(fmp4_rep.source.kind, "httpfmp4");
    assert_eq!(flv_rep.source.kind, "httpflv");
    let _ = cmaf_push.await;

    // 2. RTMP push -> HTTP-fMP4 pull saving to standard `.mp4`.
    let rtmp_url = format!("rtmp://127.0.0.1:{}/live/e2e_rtmp_to_fmp4", srv.rtmp_port);
    let rtmp_push = tokio::spawn(commands::push::execute(
        GlobalOpts::default(),
        PushArgs {
            target: rtmp_url,
            protocol: None,
            source: PushSourceKind::Synthetic,
            input: None,
            ivf_pts_as_dts: None,
            input_rate: None,
            loop_input: false,
            pace: PaceMode::Realtime,
            video_track: None,
            audio_track: None,
            duration: Some(Duration::from_secs(4)),
            synthetic: SyntheticArgs::default(),
            rtsp_transport: RtspTransportMode::Tcp,
            ice_policy: IcePolicyChoice::UdpAndTcp,
            ice_servers: Vec::new(),
            ice_restart_after: None,
            ice_restart_rebind: false,
            moq_underlay: MoqUnderlayChoice::Auto,
            moq_publish_mode: yam_client::cli::MoqPublishModeChoice::Publish,
        },
    ));
    srv.wait_stream_active("e2e_rtmp_to_fmp4").await;

    let recorded_mp4 = dir.path().join("rtmp_via_httpfmp4.mp4");
    let httpfmp4_url = format!("{}/fmp4/v1/live/e2e_rtmp_to_fmp4.mp4", srv.http_base());
    let rec_rep = timeout(
        Duration::from_secs(8),
        commands::pull::execute(
            GlobalOpts::default(),
            PullArgs {
                source: httpfmp4_url,
                protocol: Some(ProtocolChoice::Httpfmp4),
                output: Some(recorded_mp4.clone()),
                out_format: None,
                flv_mode: FlvOutputMode::Enhanced,
                discard: false,
                duration: Some(Duration::from_millis(1500)),
                max_frames: None,
                timeout: None,
                assertions: PullAssertions {
                    expect_video: Some(VideoCodecExpect::H264),
                    expect_audio: Some(AudioCodecExpect::Opus),
                    min_video_frames: Some(5),
                    min_audio_frames: Some(5),
                    max_ttff_ms: Some(3000),
                    check_monotonic_pts: false,
                },
                rtsp_transport: RtspTransportMode::Tcp,
                whep_mode: WhepModeChoice::ClientOffer,
                ice_policy: IcePolicyChoice::UdpAndTcp,
                ice_servers: Vec::new(),
                layer: None,
                switch_layer_after: Vec::new(),
                auto_layer_after: None,
                request_keyframe_after: None,
                ice_restart_after: None,
                ice_restart_rebind: false,
                moq_underlay: MoqUnderlayChoice::Auto,
                moq: Default::default(),
            },
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(rec_rep.source.kind, "httpfmp4");
    assert_eq!(rec_rep.sinks[1].kind, "mp4-file");

    let file = std::fs::File::open(&recorded_mp4).unwrap();
    let mut demux =
        mp4_adapter::demux::Mp4Demuxer::open(file, mp4_adapter::demux::Mp4DemuxConfig::default())
            .unwrap();
    assert!(!demux.file_info().is_fragmented);
    assert!(demux.file_info().total_video_samples >= 5);
    assert!(demux.file_info().total_audio_samples >= 5);
    let mut v_cnt = 0usize;
    while let Some(frame) = demux.next_frame().unwrap() {
        if matches!(frame, media_core::MediaFrame::Video { .. }) {
            v_cnt += 1;
        }
    }
    assert!(v_cnt >= 5);

    let _ = rtmp_push.await;
    srv.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_hls_pull_and_cross_protocol() {
    let srv = TestServer::start().await;

    // 1. CMAF ingest push -> HLS master.m3u8 pull + index.m3u8 pull.
    let cmaf_url = format!("{}/cmaf/v1/live/e2e_cmaf_hls", srv.http_base());
    let cmaf_push = tokio::spawn(commands::push::execute(
        GlobalOpts::default(),
        PushArgs {
            target: cmaf_url,
            protocol: Some(yam_client::cli::ProtocolChoice::Cmaf),
            source: PushSourceKind::Synthetic,
            input: None,
            ivf_pts_as_dts: None,
            input_rate: None,
            loop_input: false,
            pace: PaceMode::Realtime,
            video_track: None,
            audio_track: None,
            duration: Some(Duration::from_secs(4)),
            synthetic: SyntheticArgs {
                gop: 15,
                ..Default::default()
            },
            rtsp_transport: RtspTransportMode::Tcp,
            ice_policy: IcePolicyChoice::UdpAndTcp,
            ice_servers: Vec::new(),
            ice_restart_after: None,
            ice_restart_rebind: false,
            moq_underlay: MoqUnderlayChoice::Auto,
            moq_publish_mode: yam_client::cli::MoqPublishModeChoice::Publish,
        },
    ));
    srv.wait_stream_active("e2e_cmaf_hls").await;

    let master_url = format!("{}/hls/v1/live/e2e_cmaf_hls/master.m3u8", srv.http_base());
    let index_url = format!("{}/hls/v1/live/e2e_cmaf_hls/index.m3u8", srv.http_base());
    let make_pull = |url: String| {
        commands::pull::execute(
            GlobalOpts::default(),
            PullArgs {
                source: url,
                protocol: Some(ProtocolChoice::Hls),
                output: None,
                out_format: None,
                flv_mode: FlvOutputMode::Enhanced,
                discard: true,
                duration: Some(Duration::from_millis(2000)),
                max_frames: None,
                timeout: None,
                assertions: PullAssertions {
                    expect_video: Some(VideoCodecExpect::H264),
                    expect_audio: Some(AudioCodecExpect::Opus),
                    min_video_frames: Some(5),
                    min_audio_frames: Some(5),
                    max_ttff_ms: Some(4000),
                    check_monotonic_pts: false,
                },
                rtsp_transport: RtspTransportMode::Tcp,
                whep_mode: WhepModeChoice::ClientOffer,
                ice_policy: IcePolicyChoice::UdpAndTcp,
                ice_servers: Vec::new(),
                layer: None,
                switch_layer_after: Vec::new(),
                auto_layer_after: None,
                request_keyframe_after: None,
                ice_restart_after: None,
                ice_restart_rebind: false,
                moq_underlay: MoqUnderlayChoice::Auto,
                moq: Default::default(),
            },
        )
    };
    let (master_rep, index_rep) = timeout(Duration::from_secs(10), async {
        tokio::join!(make_pull(master_url), make_pull(index_url))
    })
    .await
    .unwrap();
    assert_eq!(master_rep.unwrap().source.kind, "hls");
    assert_eq!(index_rep.unwrap().source.kind, "hls");
    let _ = cmaf_push.await;

    // 2. Verify matrix integration for CMAF/RTMP ingest -> HLS egress.
    let matrix_rep = timeout(
        Duration::from_secs(20),
        commands::matrix::execute(
            GlobalOpts::default(),
            MatrixArgs {
                http: srv.http_base(),
                rtmp_port: Some(srv.rtmp_port),
                rtsp_port: Some(srv.rtsp_port),
                moq_port: Some(srv.moq_port),
                ingest: vec![MatrixIngest::Rtmp],
                egress: vec![MatrixEgress::Hls],
                include_advanced: false,
                stream_prefix: "hls_mat".to_owned(),
                case_duration: Duration::from_millis(2500),
            },
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(matrix_rep.total, 1);
    assert_eq!(
        matrix_rep.failed, 0,
        "matrix failures: {:?}",
        matrix_rep.cases
    );

    srv.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_dash_pull_and_cross_protocol() {
    let srv = TestServer::start().await;

    // 1. CMAF ingest push -> MPEG-DASH / LL-DASH manifest.mpd pull.
    let cmaf_url = format!("{}/cmaf/v1/live/e2e_cmaf_dash", srv.http_base());
    let cmaf_push = tokio::spawn(commands::push::execute(
        GlobalOpts::default(),
        PushArgs {
            target: cmaf_url,
            protocol: Some(yam_client::cli::ProtocolChoice::Cmaf),
            source: PushSourceKind::Synthetic,
            input: None,
            ivf_pts_as_dts: None,
            input_rate: None,
            loop_input: false,
            pace: PaceMode::Realtime,
            video_track: None,
            audio_track: None,
            duration: Some(Duration::from_secs(4)),
            synthetic: SyntheticArgs {
                gop: 15,
                ..Default::default()
            },
            rtsp_transport: RtspTransportMode::Tcp,
            ice_policy: IcePolicyChoice::UdpAndTcp,
            ice_servers: Vec::new(),
            ice_restart_after: None,
            ice_restart_rebind: false,
            moq_underlay: MoqUnderlayChoice::Auto,
            moq_publish_mode: yam_client::cli::MoqPublishModeChoice::Publish,
        },
    ));
    srv.wait_stream_active("e2e_cmaf_dash").await;

    let mpd_url = format!(
        "{}/dash/v1/live/e2e_cmaf_dash/manifest.mpd",
        srv.http_base()
    );
    let pull_rep = timeout(
        Duration::from_secs(10),
        commands::pull::execute(
            GlobalOpts::default(),
            PullArgs {
                source: mpd_url,
                protocol: Some(ProtocolChoice::Dash),
                output: None,
                out_format: None,
                flv_mode: FlvOutputMode::Enhanced,
                discard: true,
                duration: Some(Duration::from_millis(2000)),
                max_frames: None,
                timeout: None,
                assertions: PullAssertions {
                    expect_video: Some(VideoCodecExpect::H264),
                    expect_audio: Some(AudioCodecExpect::Opus),
                    min_video_frames: Some(5),
                    min_audio_frames: Some(5),
                    max_ttff_ms: Some(4000),
                    check_monotonic_pts: false,
                },
                rtsp_transport: RtspTransportMode::Tcp,
                whep_mode: WhepModeChoice::ClientOffer,
                ice_policy: IcePolicyChoice::UdpAndTcp,
                ice_servers: Vec::new(),
                layer: None,
                switch_layer_after: Vec::new(),
                auto_layer_after: None,
                request_keyframe_after: None,
                ice_restart_after: None,
                ice_restart_rebind: false,
                moq_underlay: MoqUnderlayChoice::Auto,
                moq: Default::default(),
            },
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(pull_rep.source.kind, "dash");
    let _ = cmaf_push.await;

    // 2. Verify matrix integration for RTMP ingest -> DASH egress.
    let matrix_rep = timeout(
        Duration::from_secs(20),
        commands::matrix::execute(
            GlobalOpts::default(),
            MatrixArgs {
                http: srv.http_base(),
                rtmp_port: Some(srv.rtmp_port),
                rtsp_port: Some(srv.rtsp_port),
                moq_port: Some(srv.moq_port),
                ingest: vec![MatrixIngest::Rtmp],
                egress: vec![MatrixEgress::Dash],
                include_advanced: false,
                stream_prefix: "dash_mat".to_owned(),
                case_duration: Duration::from_millis(2500),
            },
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(matrix_rep.total, 1);
    assert_eq!(
        matrix_rep.failed, 0,
        "matrix failures: {:?}",
        matrix_rep.cases
    );

    // 3. Verify failed pull into `.mp4` / `.m4s` does NOT leave a corrupt 0-byte file on disk
    //    AND NEVER deletes a user's pre-existing `.mp4` / `.m4s` file!
    let dir = tempfile::tempdir().unwrap();
    let bad_mp4 = dir.path().join("should_not_exist.mp4");
    let bad_url = format!("{}/fmp4/v1/live/nonexistent_stream.mp4", srv.http_base());
    let err = commands::pull::execute(
        GlobalOpts::default(),
        PullArgs {
            source: bad_url.clone(),
            protocol: Some(ProtocolChoice::Httpfmp4),
            output: Some(bad_mp4.clone()),
            out_format: None,
            flv_mode: FlvOutputMode::Enhanced,
            discard: false,
            duration: Some(Duration::from_millis(500)),
            max_frames: None,
            timeout: None,
            assertions: PullAssertions::default(),
            rtsp_transport: RtspTransportMode::Tcp,
            whep_mode: WhepModeChoice::ClientOffer,
            ice_policy: IcePolicyChoice::UdpAndTcp,
            ice_servers: Vec::new(),
            layer: None,
            switch_layer_after: Vec::new(),
            auto_layer_after: None,
            request_keyframe_after: None,
            ice_restart_after: None,
            ice_restart_rebind: false,
            moq_underlay: MoqUnderlayChoice::Auto,
            moq: Default::default(),
        },
    )
    .await;
    assert!(err.is_err());
    assert!(
        !bad_mp4.exists(),
        "failed pull must not leave a 0-byte .mp4 file on disk"
    );

    let existing_payload = b"existing recording bytes";
    for fname in ["existing_keep.mp4", "existing_keep.m4s"] {
        let existing_path = dir.path().join(fname);
        std::fs::write(&existing_path, existing_payload).unwrap();
        let err = commands::pull::execute(
            GlobalOpts::default(),
            PullArgs {
                source: bad_url.clone(),
                protocol: Some(ProtocolChoice::Httpfmp4),
                output: Some(existing_path.clone()),
                out_format: None,
                flv_mode: FlvOutputMode::Enhanced,
                discard: false,
                duration: Some(Duration::from_millis(500)),
                max_frames: None,
                timeout: None,
                assertions: PullAssertions::default(),
                rtsp_transport: RtspTransportMode::Tcp,
                whep_mode: WhepModeChoice::ClientOffer,
                ice_policy: IcePolicyChoice::UdpAndTcp,
                ice_servers: Vec::new(),
                layer: None,
                switch_layer_after: Vec::new(),
                auto_layer_after: None,
                request_keyframe_after: None,
                ice_restart_after: None,
                ice_restart_rebind: false,
                moq_underlay: MoqUnderlayChoice::Auto,
                moq: Default::default(),
            },
        )
        .await;
        assert!(err.is_err());
        assert_eq!(std::fs::read(&existing_path).unwrap(), existing_payload);
    }

    srv.shutdown().await;
}

fn assert_whep_track_archive(path: &std::path::Path) {
    use stream_types::tap_archive::{
        Direction, MediaKind, RtpMapSource, SessionRole, TapRecord, TapSummary,
    };

    let text = std::fs::read_to_string(path).unwrap();
    for secret in ["a=ice-", "a=fingerprint", "a=fmtp", "a=rtpmap", "io_webrtc"] {
        assert!(!text.contains(secret));
    }
    let rows: Vec<_> = text
        .lines()
        .map(|line| serde_json::from_str::<TapRecord>(line).unwrap())
        .collect();
    let session = rows[0].session_id;
    let mut remote = None;
    let mut tracks = Vec::new();
    let mut admitted = std::collections::HashSet::new();
    for row in rows {
        assert_eq!(row.session_id, session);
        assert_eq!(row.session_role, SessionRole::Pull);
        match row.summary {
            TapSummary::Sdp {
                direction,
                negotiation,
                ..
            } => match direction {
                Direction::Rx => remote = Some(negotiation.unwrap()),
                Direction::Tx => assert!(negotiation.is_none()),
            },
            TapSummary::RtpTrackConfigured(config) => {
                assert_eq!(Some(config.negotiation), remote);
                assert!(matches!(config.primary.rtpmap, RtpMapSource::Attribute(_)));
                tracks.push(config);
            }
            TapSummary::RtpAdmission { source, .. } => {
                admitted.insert((source.negotiation.unwrap(), source.track_key));
            }
            _ => {}
        }
    }
    assert_eq!(tracks.len(), 2);
    assert_ne!(tracks[0].media_index, tracks[1].media_index);
    assert_ne!(tracks[0].track_key, tracks[1].track_key);
    let track = |kind| {
        let track = tracks.iter().find(|track| track.codec == kind).unwrap();
        assert!(admitted.contains(&(track.negotiation, track.track_key)));
        track
    };
    let audio = track(MediaKind::Audio);
    assert_eq!((audio.clock_rate, audio.channels), (48_000, Some(2)));
    assert!(audio.rtx.is_none());
    let video = track(MediaKind::Video);
    assert_eq!(video.clock_rate, 90_000);
    let rtx = video
        .rtx
        .expect("WHEP offer and answer negotiate video RTX");
    assert_eq!(rtx.apt, video.primary.payload_type);
    assert_ne!(rtx.payload.format_index, video.primary.format_index);
    assert!(rtx.payload.fmtp_index.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn webrtc_and_moq_reports_cover_bounded_runs_user_cancellation_and_empty_input() {
    use yam_client::{
        cli::{MoqPublishModeChoice, ProtocolChoice},
        pipeline::{
            sinks::protocol::{ProtocolPushConfig, spawn_protocol_push_sink},
            sources::{
                protocol::{ProtocolPullConfig, spawn_protocol_pull_source},
                synthetic::spawn_synthetic_source,
            },
        },
        tap::ClientTap,
        target::{Direction, PreparedTarget, ProtocolKind},
    };

    let srv = TestServer::start().await;
    let global = GlobalOpts {
        moq_server_info: Some(srv.http_base()),
        ..Default::default()
    };

    // An explicit WHIP track plan can negotiate and close before media arrives.
    // A CLI ICE restart schedule alone cannot supply such a plan.
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    drop(tx);
    let explicit = webrtc_client::client::WhipPublishSpec {
        video_codec: Some(rtp_formats::payload_types::RtpVideoCodec::H264),
        audio_codec: Some(rtp_formats::payload_types::RtpAudioCodec::Opus),
        ..Default::default()
    };
    let report = timeout(
        Duration::from_secs(6),
        webrtc_client::client::WebRtcClient::default().push_with_spec(
            &format!("{}/webrtc/v1/whip/live/explicit_empty", srv.http_base()),
            explicit,
            rx,
            None,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(report.frames_published, 0);
    assert!(report.bytes_sent > 0);

    // Empty FLV cannot identify WHIP tracks. Both MoQ transports can exchange
    // control messages without publishing any frames.
    let dir = tempfile::tempdir().unwrap();
    let empty_flv = dir.path().join("empty.flv");
    std::fs::write(&empty_flv, b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00").unwrap();
    for (target, protocol, ice_restart_after, expected_kind) in [
        (
            format!("{}/webrtc/v1/whip/live/empty_probe", srv.http_base()),
            Some(ProtocolChoice::Whip),
            None,
            "whip-push",
        ),
        (
            format!("{}/webrtc/v1/whip/live/empty_whip", srv.http_base()),
            Some(ProtocolChoice::Whip),
            Some(Duration::from_secs(60)),
            "whip-push",
        ),
        (
            format!("moqt://127.0.0.1:{}/moq/live/empty_q", srv.moq_port),
            None,
            None,
            "moq-quic-push",
        ),
        (
            format!("https://127.0.0.1:{}/moq/live/empty_wt", srv.moq_port),
            Some(ProtocolChoice::MoqWt),
            None,
            "moq-wt-push",
        ),
    ] {
        let rep = timeout(
            Duration::from_secs(6),
            commands::push::execute(
                global.clone(),
                PushArgs {
                    target,
                    protocol,
                    source: PushSourceKind::Flv,
                    input: Some(empty_flv.display().to_string()),
                    ivf_pts_as_dts: None,
                    input_rate: None,
                    loop_input: false,
                    pace: PaceMode::Asap,
                    video_track: None,
                    audio_track: None,
                    duration: None,
                    synthetic: SyntheticArgs::default(),
                    rtsp_transport: RtspTransportMode::Tcp,
                    ice_policy: IcePolicyChoice::UdpAndTcp,
                    ice_servers: Vec::new(),
                    ice_restart_after,
                    ice_restart_rebind: false,
                    moq_underlay: MoqUnderlayChoice::Auto,
                    moq_publish_mode: MoqPublishModeChoice::Publish,
                },
            ),
        )
        .await
        .unwrap();
        if expected_kind == "whip-push" {
            assert!(matches!(
                rep,
                Err(yam_client::errors::ClientError::WebRtc(
                    webrtc_client::errors::WebRtcClientError::NoSupportedMediaTracks
                ))
            ));
            continue;
        }
        let rep = rep.unwrap();
        assert_eq!(rep.source.kind, "flv");
        assert_eq!(rep.source.frames_emitted, 0);
        assert_eq!(rep.source.bytes_received, Some(13));
        assert_eq!(rep.frames_forwarded, 0);
        assert_eq!(rep.sinks[0].kind, expected_kind);
        assert_eq!(rep.sinks[0].frames_consumed, 0);
        assert!(
            rep.sinks[0].bytes_sent > 0,
            "expected measured handshake/close wire bytes for {expected_kind}"
        );
    }

    // 1b. Bounded `--duration` push across WHIP, MoQ Raw QUIC, and MoQ WebTransport (graceful EOF drain).
    for (target, protocol, expected_kind) in [
        (
            format!("{}/webrtc/v1/whip/live/dur_whip", srv.http_base()),
            Some(ProtocolChoice::Whip),
            "whip-push",
        ),
        (
            format!("moqt://127.0.0.1:{}/moq/live/dur_moq_q", srv.moq_port),
            None,
            "moq-quic-push",
        ),
        (
            format!("https://127.0.0.1:{}/moq/live/dur_moq_wt", srv.moq_port),
            Some(ProtocolChoice::MoqWt),
            "moq-wt-push",
        ),
    ] {
        let rep = timeout(
            Duration::from_secs(8),
            commands::push::execute(
                global.clone(),
                PushArgs {
                    target,
                    protocol,
                    source: PushSourceKind::Synthetic,
                    input: None,
                    ivf_pts_as_dts: None,
                    input_rate: None,
                    loop_input: false,
                    pace: PaceMode::Realtime,
                    video_track: None,
                    audio_track: None,
                    duration: Some(Duration::from_millis(900)),
                    synthetic: SyntheticArgs {
                        gop: 6,
                        ..Default::default()
                    },
                    rtsp_transport: RtspTransportMode::Tcp,
                    ice_policy: IcePolicyChoice::UdpAndTcp,
                    ice_servers: Vec::new(),
                    ice_restart_after: None,
                    ice_restart_rebind: false,
                    moq_underlay: MoqUnderlayChoice::Auto,
                    moq_publish_mode: MoqPublishModeChoice::Publish,
                },
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(rep.source.kind, "synthetic");
        assert_eq!(rep.source.bytes_received, None);
        assert!(rep.frames_forwarded > 0);
        assert_eq!(rep.sinks[0].kind, expected_kind);
        assert!(rep.sinks[0].frames_consumed > 0);
        assert!(rep.sinks[0].frames_consumed <= rep.frames_forwarded);
        assert!(rep.sinks[0].bytes_sent > 0);
    }

    // 2. WebRTC (WHIP + WHEP) and MoQ (Raw QUIC + WebTransport): bounded pull + user-cancelled push & pull.
    struct Case {
        stream: &'static str,
        push_url: String,
        push_proto: ProtocolKind,
        push_kind: &'static str,
        pull_url: String,
        pull_proto: ProtocolKind,
        pull_choice: Option<ProtocolChoice>,
        pull_kind: &'static str,
    }

    let cases = [
        Case {
            stream: "io_webrtc",
            push_url: format!("{}/webrtc/v1/whip/live/io_webrtc", srv.http_base()),
            push_proto: ProtocolKind::Whip,
            push_kind: "whip-push",
            pull_url: format!("{}/webrtc/v1/whep/live/io_webrtc", srv.http_base()),
            pull_proto: ProtocolKind::Whep,
            pull_choice: Some(ProtocolChoice::Whep),
            pull_kind: "whep",
        },
        Case {
            stream: "io_moq_quic",
            push_url: format!("moqt://127.0.0.1:{}/moq/live/io_moq_quic", srv.moq_port),
            push_proto: ProtocolKind::MoqRawQuic,
            push_kind: "moq-quic-push",
            pull_url: format!("moqt://127.0.0.1:{}/moq/live/io_moq_quic", srv.moq_port),
            pull_proto: ProtocolKind::MoqRawQuic,
            pull_choice: None,
            pull_kind: "moq-quic",
        },
        Case {
            stream: "io_moq_wt",
            push_url: format!("https://127.0.0.1:{}/moq/live/io_moq_wt", srv.moq_port),
            push_proto: ProtocolKind::MoqWebTransport,
            push_kind: "moq-wt-push",
            pull_url: format!("https://127.0.0.1:{}/moq/live/io_moq_wt", srv.moq_port),
            pull_proto: ProtocolKind::MoqWebTransport,
            pull_choice: Some(ProtocolChoice::MoqWt),
            pull_kind: "moq-wt",
        },
    ];

    for case in cases {
        let push_cancel = CancellationToken::new();
        let src = spawn_synthetic_source(
            SyntheticArgs {
                gop: 6,
                ..Default::default()
            },
            push_cancel.clone(),
        )
        .unwrap();
        let sink = spawn_protocol_push_sink(
            ProtocolPushConfig {
                target: PreparedTarget::parse(
                    &case.push_url,
                    Some(case.push_proto),
                    Direction::Push,
                )
                .unwrap(),
                global: global.clone(),
                rtsp_transport: RtspTransportMode::Tcp,
                ice_policy: IcePolicyChoice::UdpAndTcp,
                ice_servers: Vec::new(),
                ice_restart_after: None,
                ice_restart_rebind: false,
                simulcast: Vec::new(),
                moq_underlay: MoqUnderlayChoice::Auto,
                moq_publish_mode: MoqPublishModeChoice::Publish,
                source: src.capabilities.clone(),
            },
            ClientTap::Noop(client_utils::tap::NoopTap),
            push_cancel.clone(),
        )
        .unwrap();
        let push_cancel_run = push_cancel.clone();
        let push_task = tokio::spawn(async move {
            run_fanout_pump(src, vec![sink], None, None, push_cancel_run).await
        });

        srv.wait_stream_active(case.stream).await;

        // 2a. Bounded `--duration` pull via CLI execute.
        let whep_tap =
            (case.pull_proto == ProtocolKind::Whep).then(|| dir.path().join("whep.jsonl"));
        let bounded_pull = timeout(
            Duration::from_secs(8),
            commands::pull::execute(
                GlobalOpts {
                    tap_out: whep_tap.clone(),
                    ..global.clone()
                },
                PullArgs {
                    source: case.pull_url.clone(),
                    protocol: case.pull_choice,
                    output: None,
                    out_format: None,
                    flv_mode: FlvOutputMode::Enhanced,
                    discard: false,
                    duration: Some(Duration::from_millis(1800)),
                    max_frames: None,
                    timeout: None,
                    assertions: PullAssertions {
                        expect_video: Some(VideoCodecExpect::H264),
                        expect_audio: Some(AudioCodecExpect::Opus),
                        min_video_frames: Some(2),
                        min_audio_frames: Some(2),
                        max_ttff_ms: Some(4000),
                        check_monotonic_pts: false,
                    },
                    rtsp_transport: RtspTransportMode::Tcp,
                    whep_mode: WhepModeChoice::ClientOffer,
                    ice_policy: IcePolicyChoice::UdpAndTcp,
                    ice_servers: Vec::new(),
                    layer: None,
                    switch_layer_after: Vec::new(),
                    auto_layer_after: None,
                    request_keyframe_after: None,
                    ice_restart_after: None,
                    ice_restart_rebind: false,
                    moq_underlay: MoqUnderlayChoice::Auto,
                    moq: Default::default(),
                },
            ),
        )
        .await
        .unwrap()
        .unwrap();
        if let Some(path) = &whep_tap {
            assert_whep_track_archive(path);
        }
        assert_eq!(bounded_pull.source.kind, case.pull_kind);
        assert!(bounded_pull.frames_forwarded >= 4);
        assert!(
            bounded_pull.source.frames_emitted >= bounded_pull.frames_forwarded,
            "expected source frames_emitted ({}) >= forwarded media ({}) for {}",
            bounded_pull.source.frames_emitted,
            bounded_pull.frames_forwarded,
            case.pull_kind
        );
        assert!(
            bounded_pull.source.bytes_received.unwrap_or(0) > 0,
            "expected nonzero rx_bytes for {}",
            case.pull_kind
        );

        // 2b. User cancellation (Ctrl-C CancellationToken) on unbounded pull.
        let pull_cancel = CancellationToken::new();
        let pull_src = spawn_protocol_pull_source(
            ProtocolPullConfig {
                target: PreparedTarget::parse(
                    &case.pull_url,
                    Some(case.pull_proto),
                    Direction::Pull,
                )
                .unwrap(),
                global: global.clone(),
                rtsp_transport: RtspTransportMode::Tcp,
                whep_mode: WhepModeChoice::ClientOffer,
                ice_policy: IcePolicyChoice::UdpAndTcp,
                ice_servers: Vec::new(),
                layer: None,
                switch_layer_after: Vec::new(),
                auto_layer_after: None,
                request_keyframe_after: None,
                ice_restart_after: None,
                ice_restart_rebind: false,
                moq_underlay: MoqUnderlayChoice::Auto,
                moq: Default::default(),
                ordered: false,
            },
            ClientTap::Noop(client_utils::tap::NoopTap),
            pull_cancel.clone(),
        )
        .unwrap();
        let stats_sink = spawn_stats_sink("stats");
        let pull_cancel_run = pull_cancel.clone();
        let pull_task = tokio::spawn(async move {
            run_fanout_pump(pull_src, vec![stats_sink], None, None, pull_cancel_run).await
        });
        // Poll via stream snapshot or wait until stats sink receives frames before cancelling.
        tokio::time::sleep(Duration::from_millis(1200)).await;
        pull_cancel.cancel();
        let cancelled_pull = timeout(Duration::from_secs(6), pull_task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(cancelled_pull.source.kind, case.pull_kind);
        assert!(cancelled_pull.source.frames_emitted > 0);
        assert!(cancelled_pull.source.bytes_received.unwrap_or(0) > 0);
        assert!(cancelled_pull.sinks[0].frames_consumed > 0);

        // 2c. User cancellation (Ctrl-C CancellationToken) on unbounded push.
        push_cancel.cancel();
        let cancelled_push = timeout(Duration::from_secs(6), push_task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(cancelled_push.source.kind, "synthetic");
        assert_eq!(cancelled_push.source.bytes_received, None);
        assert!(cancelled_push.frames_forwarded > 0);
        assert_eq!(cancelled_push.sinks[0].kind, case.push_kind);
        assert!(cancelled_push.sinks[0].frames_consumed > 0);
        assert!(
            cancelled_push.sinks[0].frames_consumed <= cancelled_push.frames_forwarded,
            "sink frames_consumed ({}) must not exceed forwarded Video+Audio frames ({}) for {}",
            cancelled_push.sinks[0].frames_consumed,
            cancelled_push.frames_forwarded,
            case.push_kind
        );
        assert!(cancelled_push.sinks[0].bytes_sent > 0);
    }

    srv.shutdown().await;
}

#[tokio::test]
async fn synthetic_gb28181_push_defaults_to_pcmu_and_explicit_opus_fails_closed() {
    use gb28181_server::{Gb28181Server, Gb28181ServerConfig};
    use sip_formats::GbDeviceId;
    use yam_client::cli::SyntheticAudioChoice;

    let center = StreamCenter::new();
    let tx = center.handle();
    let mut tasks = ServiceTasks::new(center);
    let auth = AdmissionService::local_development();

    let server_id = GbDeviceId::try_new("34020000002000000001").unwrap();
    let device_id = GbDeviceId::try_new("34020000001180000001").unwrap();
    let channel_id = GbDeviceId::try_new("34020000001320000001").unwrap();
    let gb = Gb28181Server::new(
        Gb28181ServerConfig {
            address: Ipv4Addr::LOCALHOST.into(),
            sip_port: 0,
            server_id: server_id.clone(),
            domain: "3402000000".to_owned(),
            realm: "3402000000".to_owned(),
            shared_password: Some("gb-secret".to_owned()),
            auto_invite_channels: true,
            ..Default::default()
        },
        tx.clone(),
        auth,
    )
    .prepare()
    .await
    .unwrap();
    let sip_port = gb.bound_sip_port();
    tasks.start(|stop| gb.run_until(stop));

    let target = format!(
        "sip://{device_id}:gb-secret@127.0.0.1:{sip_port}/{server_id}?transport=udp&channel={channel_id}"
    );
    let make_args = |audio: Option<SyntheticAudioChoice>| PushArgs {
        target: target.clone(),
        protocol: None,
        source: PushSourceKind::Synthetic,
        input: None,
        ivf_pts_as_dts: None,
        input_rate: None,
        loop_input: false,
        pace: PaceMode::Realtime,
        video_track: None,
        audio_track: None,
        duration: Some(Duration::from_millis(600)),
        synthetic: SyntheticArgs {
            audio,
            size: (160, 96),
            fps: 15,
            gop: 15,
            ..Default::default()
        },
        rtsp_transport: RtspTransportMode::Tcp,
        ice_policy: IcePolicyChoice::UdpAndTcp,
        ice_servers: Vec::new(),
        ice_restart_after: None,
        ice_restart_rebind: false,
        moq_underlay: MoqUnderlayChoice::Auto,
        moq_publish_mode: yam_client::cli::MoqPublishModeChoice::Publish,
    };

    let ok_report = timeout(
        Duration::from_secs(5),
        commands::push::execute(GlobalOpts::default(), make_args(None)),
    )
    .await
    .unwrap()
    .expect("default synthetic GB28181 push should auto-select PCMU and succeed");
    assert_eq!(ok_report.sinks[0].kind, "gb28181-push");
    assert!(ok_report.sinks[0].bytes_sent > 0);

    let err = timeout(
        Duration::from_secs(5),
        commands::push::execute(
            GlobalOpts::default(),
            make_args(Some(SyntheticAudioChoice::Opus)),
        ),
    )
    .await
    .unwrap()
    .expect_err("explicit --audio opus must fail closed on GB28181 MPEG-PS");
    assert_eq!(err.public_message(), "mpegps.unsupported_codec");

    tasks.shutdown().await;
}

#[path = "e2e/local_av2.rs"]
mod local_av2;
#[path = "e2e/local_ivf.rs"]
mod local_ivf;
#[path = "e2e/local_vvc.rs"]
mod local_vvc;

#[path = "e2e/local_ts.rs"]
mod local_ts;

#[path = "e2e/whip.rs"]
mod whip;
