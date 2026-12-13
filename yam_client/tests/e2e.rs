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
use rtmp_server::{config::RtmpSessionConfig, server::RtmpServer};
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
        MatrixIngest, MoqUnderlayChoice, PaceMode, PipeArgs, PullArgs, PullAssertions, PushArgs,
        PushSourceKind, RtspTransportMode, SyntheticArgs, TurnArgs, VideoCodecExpect,
        WhepModeChoice,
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
                chunk_size: 60000,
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
            .with_observability(obs_hub)
            .with_protocols_info(ServerProtocolsInfo {
                version: "0.1.0".into(),
                http: ProtocolEndpointInfo {
                    enabled: true,
                    port: http_port,
                },
                rtmp: ProtocolEndpointInfo {
                    enabled: true,
                    port: rtmp_port,
                },
                rtsp: ProtocolEndpointInfo {
                    enabled: true,
                    port: rtsp_port,
                },
                webrtc_udp: ProtocolEndpointInfo {
                    enabled: true,
                    port: webrtc_port,
                },
                moq: MoqEndpointInfo {
                    enabled: true,
                    port: moq_port,
                    webtransport_path: "/moq".into(),
                    cert_sha256_hashes: initial_hashes,
                },
                monitoring: None,
            })
            .with_moq_cert_hashes_getter(Arc::new(move || cert_hashes.current_sha256_hashes()));
        tasks.start(|stop| http.run_until(stop));

        Self {
            http_port,
            rtmp_port,
            rtsp_port,
            moq_port,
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
            loop_input: false,
            pace: PaceMode::Realtime,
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
                protocol: None,
                output: Some(flv_out.clone()),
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
                moq_fetch: None,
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
            loop_input: false,
            pace: PaceMode::Realtime,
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
            in_protocol: None,
            out_protocol: None,
            loop_input: false,
            pace: PaceMode::Realtime,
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
                moq_fetch: None,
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
    assert!(std::fs::metadata(&flv_out).unwrap().len() > 100);

    let _ = push_handle.await.unwrap().unwrap();
    srv.shutdown().await;
}

#[tokio::test]
async fn matrix_verifies_cross_protocol_ingest_egress_and_advanced() {
    let srv = TestServer::start().await;
    let report = timeout(
        Duration::from_secs(240),
        commands::matrix::execute(
            GlobalOpts::default(),
            MatrixArgs {
                http: srv.http_base(),
                rtmp_port: Some(srv.rtmp_port),
                rtsp_port: Some(srv.rtsp_port),
                moq_port: Some(srv.moq_port),
                ingest: vec![
                    MatrixIngest::Rtmp,
                    MatrixIngest::Rtsp,
                    MatrixIngest::Whip,
                    MatrixIngest::MoqQuic,
                    MatrixIngest::MoqWt,
                ],
                egress: vec![
                    MatrixEgress::Httpflv,
                    MatrixEgress::HttpflvStd,
                    MatrixEgress::Rtmp,
                    MatrixEgress::Rtsp,
                    MatrixEgress::Whep,
                    MatrixEgress::WhepServerOffer,
                    MatrixEgress::MoqQuic,
                    MatrixEgress::MoqWt,
                ],
                include_advanced: true,
                stream_prefix: "e2e_mtx".into(),
                case_duration: Duration::from_millis(2500),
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
    assert_eq!(
        report.failed, 0,
        "matrix had {} failures: {failed:?}",
        report.failed
    );
    assert_eq!(report.total, 44);
    srv.shutdown().await;
}

#[tokio::test]
async fn turn_command_verifies_allocation_and_udp_echo() {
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
    );
    let stop = CancellationToken::new();
    let srv_task = tokio::spawn(turn_srv.from_udp(turn_sock).serve(stop.clone()));

    let report = timeout(
        Duration::from_secs(8),
        commands::turn::execute(TurnArgs {
            server: format!("turn://{turn_addr}"),
            username: "alice".into(),
            password: "secret".into(),
            peer: None,
            bind: "127.0.0.1:0".parse().unwrap(),
            count: 3,
            payload_bytes: 48,
            timeout: Duration::from_secs(5),
        }),
    )
    .await
    .unwrap()
    .unwrap();

    assert_eq!(report.packets_sent, 3);
    assert_eq!(report.packets_received, 3);
    assert!(!report.relayed_addr.is_empty());

    stop.cancel();
    srv_task.await.unwrap().unwrap();
}
