//! Real loopback protocol servers. Each node has a separate stream center.
use std::{net::Ipv4Addr, time::Duration};

use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
use codec_common::{
    audio::{AudioCodecCommon, OpusConfig},
    video::VideoCodecCommon,
};
use http_server::server::HttpServer;
use moq_server::{config::MoqServerConfig, server::MoqServer};
use rtmp_server::{
    config::{ChunkSize, RtmpSessionConfig},
    server::RtmpServer,
};
use rtsp_server::server::RtspServer;
use server_utils::{auth::AdmissionService, playback::Playback};
use stream_center::{
    errors::StreamCenterError,
    events::{Publication, PublishRequest, StreamDescription, SubscribeRequest},
    gop::MediaFrame,
    stream_center::{StreamCenter, StreamCenterHandle},
    stream_source::{PlayProtocol, PublishProtocol},
};
use stream_relay::{
    CmafMethod, EndpointOptions, MoqPublishMode, Protocol, Pull, Push, RelayError,
    RtspTransportPreference, SessionEnd, WhepSignalingMode,
};
use stream_types::StreamIdentifier;
use tokio::{
    net::TcpListener,
    time::{sleep, timeout},
};
use tokio_util::sync::CancellationToken;
use webrtc_server::{
    config::{IceTcp, WebRtcServerConfig},
    server::WebRtcServer,
};

#[path = "../../servers/utils/tests/support/services.rs"]
mod services_owner;
use services_owner::ServiceTasks;
#[path = "relay_sessions/demand.rs"]
mod demand;
#[path = "common/live.rs"]
mod live;
#[path = "common/http.rs"]
mod loopback;
#[path = "relay_sessions/negotiation.rs"]
mod negotiation;
#[path = "relay_sessions/runtime.rs"]
mod runtime;
#[path = "relay_sessions/supervised.rs"]
mod supervised;

const LIMIT: Duration = Duration::from_secs(10);

fn stream(key: &str) -> StreamIdentifier {
    StreamIdentifier::new("live".into(), key.into()).unwrap()
}

struct Node {
    playback: Playback,
    center: StreamCenterHandle,
    tasks: ServiceTasks,
}

impl Node {
    fn new() -> Self {
        Self::with_media_events(Default::default())
    }

    fn with_media_events(events: media_event_dispatch::Reporter) -> Self {
        let center = StreamCenter::new().with_media_events(events);
        Self {
            playback: Playback::default(),
            center: center.handle(),
            tasks: ServiceTasks::new(center),
        }
    }

    async fn publish(&self, name: &str) -> Publication {
        self.center
            .publish(PublishRequest::new(PublishProtocol::RTMP, stream(name)))
            .await
            .unwrap()
    }

    async fn ready(&self, name: &str) -> StreamDescription {
        loop {
            match self.center.describe(&stream(name)).await {
                Ok(desc) if desc.video_config.is_some() && desc.audio_config.is_some() => {
                    return desc;
                }
                Ok(_) | Err(StreamCenterError::StreamNotFound(_)) => {
                    sleep(Duration::from_millis(5)).await
                }
                Err(error) => panic!("unexpected describe failure: {error:?}"),
            }
        }
    }

    async fn endpoint(
        &mut self,
        scheme: &str,
        name: &str,
        options: &mut EndpointOptions,
    ) -> String {
        let url_scheme = match scheme {
            "moq-quic" => "moqt",
            "moq-wt" => "https",
            _ => return self.serve(scheme, name).await,
        };
        let server = MoqServer::new(
            MoqServerConfig {
                address: Ipv4Addr::LOCALHOST.into(),
                port: 0,
                ..Default::default()
            },
            self.center.clone(),
            AdmissionService::local_development(),
        )
        .prepare(self.tasks.cancellation())
        .await
        .unwrap()
        .with_playback(self.playback.clone());
        let port = server.bound_port();
        options.moq_cert_sha256_hashes = Some(server.cert_hashes_handle().current_sha256_hashes());
        self.tasks.start(|stop| server.run_until(stop));
        format!("{url_scheme}://127.0.0.1:{port}/moq/live/{name}")
    }

    async fn serve(&mut self, scheme: &str, name: &str) -> String {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let auth = AdmissionService::local_development();
        let center = self.center.clone();
        match scheme {
            "rtmp" => {
                let server = RtmpServer::new(
                    listener,
                    RtmpSessionConfig {
                        chunk_size: ChunkSize::try_from(4096).unwrap(),
                        write_timeout_ms: 5000,
                        read_timeout_ms: 5000,
                    },
                    center,
                    auth,
                )
                .with_playback(self.playback.clone());
                self.tasks.start(|stop| server.run_until(stop));
            }
            "rtsp" => {
                let server =
                    RtspServer::new(listener, center, auth).with_playback(self.playback.clone());
                self.tasks.start(|stop| server.run_until(stop));
            }
            "whep" | "whip" => {
                let server = WebRtcServer::new(
                    WebRtcServerConfig {
                        address: "127.0.0.1".parse().unwrap(),
                        port: 0,
                        candidate_ips: "127.0.0.1".parse().unwrap(),
                        ice_tcp: IceTcp::Disabled,
                        ..Default::default()
                    },
                    center.clone(),
                )
                .prepare()
                .await
                .unwrap();
                let server = server.with_playback(self.playback.clone());
                let signaling = server.signaling();
                self.tasks.start(|stop| server.run_until(stop));
                let server = HttpServer::try_new(listener, center, Some(signaling), auth).unwrap();
                self.tasks.start(|stop| server.run_until(stop));
                return format!("http://{addr}/webrtc/v1/{scheme}/live/{name}");
            }
            "http" | "httpfmp4" | "hls" | "dash" | "cmaf" => {
                let config = http_server::sessions::cmaf_packager::CmafPackagerConfig::builder()
                    .segmenter(mp4_adapter::cmaf::CmafSegmenterConfig {
                        min_segment_duration_ns: 300_000_000,
                        target_segment_duration_ns: 600_000_000,
                        part_target_duration_ns: 150_000_000,
                        max_segment_duration_ns: 2_000_000_000,
                        ..Default::default()
                    })
                    .idle_timeout(Duration::from_millis(1500))
                    .build()
                    .unwrap();
                let server = HttpServer::try_new(listener, center, None, auth)
                    .unwrap()
                    .with_cmaf_packager_config(config)
                    .with_playback(self.playback.clone());
                self.tasks.start(|stop| server.run_until(stop));
                let path = match scheme {
                    "http" => format!("live_stream/v1/live/{name}.flv"),
                    "httpfmp4" => format!("fmp4/v1/live/{name}.mp4"),
                    "hls" => format!("hls/v1/live/{name}/master.m3u8"),
                    "dash" => format!("dash/v1/live/{name}/manifest.mpd"),
                    "cmaf" => format!("cmaf/v1/live/{name}"),
                    _ => unreachable!(),
                };
                return format!("http://{addr}/{path}");
            }
            _ => unreachable!(),
        }
        format!("{scheme}://{addr}/live/{name}")
    }

    async fn verify_media(&self) {
        self.verify_tracks(AudioCodecCommon::AAC).await;
    }

    async fn verify_tracks(&self, expected_audio: AudioCodecCommon) {
        let desc = self.ready("out").await;
        let mut viewer = self
            .center
            .subscribe(SubscribeRequest::same_publication(
                PlayProtocol::RTMP,
                desc.key(),
                Default::default(),
            ))
            .await
            .unwrap();
        let (mut video, mut audio) = (false, false);
        let mut timestamps = Vec::new();
        let mut samples = 0;
        while timestamps.len() < 3 || samples < 2 {
            let frame = viewer.recv().await.unwrap().expect("edge closed early");
            let ts = frame.get_decode_timestamp_ms();
            match frame {
                MediaFrame::VideoConfig { config, .. } => {
                    assert_eq!(
                        VideoCodecCommon::from(config.as_ref()),
                        VideoCodecCommon::AVC
                    );
                    video = true;
                }
                MediaFrame::AudioConfig { config, .. } => {
                    assert_eq!(AudioCodecCommon::from(config.as_ref()), expected_audio);
                    audio = true;
                }
                MediaFrame::Audio { payload, .. } => {
                    assert!(audio);
                    assert_eq!(payload.as_ref(), live::AUDIO_PACKET);
                    samples += 1;
                }
                MediaFrame::Video { .. } => {
                    assert!(video && frame.is_video_key_frame());
                    timestamps.push(ts);
                }
                MediaFrame::Metadata { .. } => {}
            }
        }
        assert!(timestamps.windows(2).all(|p| p[1] > p[0]), "{timestamps:?}");
        viewer.close().await.unwrap();
    }
}

async fn verify_feedback(edge: &Node, origin: &mut Publication) {
    let viewer = edge
        .center
        .subscribe(SubscribeRequest::current(
            PlayProtocol::RTMP,
            stream("out"),
            Default::default(),
        ))
        .await
        .unwrap();
    // Discard startup requests and allow the RTCP PLI rate limiter to settle.
    while let Ok(request) = timeout(Duration::from_millis(550), origin.recv_control()).await {
        request.expect("publisher control closed early");
    }
    viewer.request_keyframe().unwrap();
    assert_eq!(
        timeout(Duration::from_secs(2), origin.recv_control())
            .await
            .unwrap(),
        Some(stream_center::control::StreamControl::RequestKeyFrame)
    );
    viewer.close().await.unwrap();
}

async fn cascade(
    input_kind: &str,
    output_kind: &str,
    mut input_options: EndpointOptions,
    mut output_options: EndpointOptions,
) {
    let mut origin = Node::new();
    let middle = Node::new();
    let mut edge = Node::new();
    let mut input = origin.endpoint(input_kind, "in", &mut input_options).await;
    let trace = if input_kind == "whep" {
        Some(
            negotiation::WhepTrace::observe(
                &mut origin,
                &mut input,
                input_options.whep_mode.unwrap_or_default(),
            )
            .await,
        )
    } else {
        None
    };
    let output = edge.endpoint(output_kind, "out", &mut output_options).await;
    let feedback = output_kind == "whip"
        || (input_kind == "rtsp" && output_kind == "rtsp")
        || output_options.moq_publish_mode == Some(MoqPublishMode::PublishNamespace);
    let mut publisher = origin.publish("in").await;
    let audio = if input_kind == "whep" {
        OpusConfig::default().into()
    } else {
        AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap().into()
    };
    let pull = Pull::try_with_options(&input, stream("copy"), input_options).unwrap();
    let push = Push::try_with_options(stream("copy"), &output, output_options).unwrap();
    let stop = CancellationToken::new();
    let transfer = async {
        let ingest = async {
            origin.ready("in").await;
            pull.run(&middle.center, stop.clone()).await.unwrap()
        };
        let publish = async {
            middle.ready("copy").await;
            push.run(&middle.center, CancellationToken::new())
                .await
                .unwrap()
        };
        let verify = async {
            let expected_audio = AudioCodecCommon::from(&audio);
            tokio::select! {
                _ = live::feed(&publisher, audio) => unreachable!(),
                _ = edge.verify_tracks(expected_audio) => {}
            }
            if feedback {
                verify_feedback(&edge, &mut publisher).await;
            }
            assert_eq!(middle.ready("copy").await.subscriber_count, 1);
            stop.cancel();
        };
        let (first, second, ()) = tokio::join!(Box::pin(ingest), Box::pin(publish), verify);
        assert_eq!(first.end, SessionEnd::Stopped);
        assert_eq!(second.end, SessionEnd::SourceEnded);
        assert_eq!(first.publication, second.publication);
        assert!(first.publication.is_some() && first.samples >= 5 && second.samples >= 5);
        assert_ne!(first.session_id, second.session_id);
        if let Some(trace) = trace {
            trace.verify();
        }
        let next = middle.publish("copy").await;
        assert_ne!(first.publication, Some(next.id()));
        next.close().await.unwrap();
        // Remote teardown may race our local release on separate event loops.
        loop {
            if matches!(
                edge.center.describe(&stream("out")).await,
                Err(StreamCenterError::StreamNotFound(_))
            ) && origin.ready("in").await.subscriber_count == 0
            {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    };
    Box::pin(transfer).await;
    publisher.close().await.unwrap();
    tokio::join!(
        origin.tasks.shutdown(),
        middle.tasks.shutdown(),
        edge.tasks.shutdown()
    );
}

async fn to_rtmp(source: &str) {
    timeout(
        LIMIT,
        Box::pin(cascade(
            source,
            "rtmp",
            Default::default(),
            Default::default(),
        )),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn rtmp_pull_then_rtmp_push() {
    to_rtmp("rtmp").await;
}

#[tokio::test]
async fn rtsp_interleaved_pull_then_rtmp_push() {
    to_rtmp("rtsp").await;
}

#[tokio::test]
async fn http_flv_pull_then_rtmp_push() {
    to_rtmp("http").await;
}

async fn to_cmaf(kind: &str, protocol: Protocol, method: CmafMethod) {
    let input = EndpointOptions {
        protocol: Some(protocol),
        ..Default::default()
    };
    let output = EndpointOptions {
        protocol: Some(Protocol::Cmaf),
        cmaf_method: Some(method),
        ..Default::default()
    };
    timeout(LIMIT, Box::pin(cascade(kind, "cmaf", input, output)))
        .await
        .unwrap();
}

#[tokio::test]
async fn http_fmp4_to_cmaf() {
    to_cmaf("httpfmp4", Protocol::HttpFmp4, CmafMethod::Post).await;
}

#[tokio::test]
async fn hls_to_cmaf() {
    to_cmaf("hls", Protocol::Hls, CmafMethod::Put).await;
}

#[tokio::test]
async fn dash_to_cmaf() {
    to_cmaf("dash", Protocol::Dash, CmafMethod::Post).await;
}

#[tokio::test]
async fn moq_relays_between_raw_quic_and_webtransport_with_both_publication_modes() {
    for (source, from, destination, to, mode) in [
        (
            "moq-quic",
            Protocol::MoqQuic,
            "moq-wt",
            Protocol::MoqWt,
            None,
        ),
        (
            "moq-wt",
            Protocol::MoqWt,
            "moq-quic",
            Protocol::MoqQuic,
            Some(MoqPublishMode::PublishNamespace),
        ),
    ] {
        let input = EndpointOptions {
            protocol: Some(from),
            ..Default::default()
        };
        let output = EndpointOptions {
            protocol: Some(to),
            moq_publish_mode: mode,
            ..Default::default()
        };
        timeout(LIMIT, Box::pin(cascade(source, destination, input, output)))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn whep_to_whip_relays_opus_and_feedback_with_either_offer_mode() {
    for whep_mode in [None, Some(WhepSignalingMode::ServerOffer)] {
        let input = EndpointOptions {
            protocol: Some(Protocol::Whep),
            whep_mode,
            ..Default::default()
        };
        let output = EndpointOptions {
            protocol: Some(Protocol::Whip),
            ..Default::default()
        };
        timeout(LIMIT, Box::pin(cascade("whep", "whip", input, output)))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn rtsp_ingest_and_egress_use_the_selected_transport_and_release_both_peers() {
    for transport in [
        RtspTransportPreference::TcpInterleaved,
        RtspTransportPreference::UdpUnicast,
        RtspTransportPreference::UdpWithTcpFallback,
    ] {
        let options = EndpointOptions {
            rtsp_transport: Some(transport),
            ..Default::default()
        };
        timeout(
            LIMIT,
            Box::pin(cascade("rtsp", "rtsp", options.clone(), options)),
        )
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn missing_source_does_not_dial_and_cancel_releases_a_stalled_target() {
    let node = Node::new();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let url = format!("rtmp://{}/live/out", listener.local_addr().unwrap());
    let push = Push::try_new(stream("in"), &url).unwrap();
    let result = push.run(&node.center, CancellationToken::new()).await;
    assert!(matches!(
        result,
        Err(RelayError::Center(StreamCenterError::StreamNotFound(_)))
    ));
    assert!(
        timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
    let publisher = node.publish("in").await;
    let stop = CancellationToken::new();
    let stall = async {
        let (_connection, _) = listener.accept().await.unwrap();
        assert_eq!(
            node.center
                .describe(&stream("in"))
                .await
                .unwrap()
                .subscriber_count,
            1
        );
        stop.cancel();
    };
    let (report, ()) = timeout(LIMIT, async {
        tokio::join!(push.run(&node.center, stop.clone()), stall)
    })
    .await
    .unwrap();
    assert_eq!(report.unwrap().end, SessionEnd::Stopped);
    assert_eq!(
        node.center
            .describe(&stream("in"))
            .await
            .unwrap()
            .subscriber_count,
        0
    );
    publisher.close().await.unwrap();
    node.tasks.shutdown().await;
}

#[tokio::test]
async fn missing_upstream_and_local_conflict_never_replace_a_publisher() {
    let mut origin = Node::new();
    let local = Node::new();
    let url = origin.serve("rtmp", "in").await;
    let pull = Pull::try_new(&url, stream("copy")).unwrap();
    let result = timeout(
        LIMIT,
        Box::pin(pull.run(&local.center, CancellationToken::new())),
    )
    .await
    .unwrap();
    assert!(matches!(result, Err(RelayError::Rtmp(_))), "{result:?}");
    let existing = local.publish("copy").await;
    let publisher = origin.publish("in").await;
    let feed = live::feed(
        &publisher,
        AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap().into(),
    );
    let conflict = async {
        origin.ready("in").await;
        let result = pull.run(&local.center, CancellationToken::new()).await;
        assert!(
            matches!(
                result,
                Err(RelayError::Center(StreamCenterError::DuplicateStream(_)))
            ),
            "{result:?}"
        );
        assert_eq!(
            local.center.describe(&stream("copy")).await.unwrap().key(),
            *existing.key()
        );
    };
    tokio::select! {
        _ = feed => unreachable!(),
        result = timeout(LIMIT, Box::pin(conflict)) => result.unwrap(),
    }
    publisher.close().await.unwrap();
    existing.close().await.unwrap();
    tokio::join!(origin.tasks.shutdown(), local.tasks.shutdown());
}

#[tokio::test]
async fn stalled_http_headers_timeout_before_claiming_a_name() {
    use tokio::io::AsyncReadExt;

    let node = Node::new();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let url = format!("http://{}/live.flv", listener.local_addr().unwrap());
    let pull = Pull::try_new(&url, stream("in")).unwrap();
    let stall = async {
        let (mut connection, _) = listener.accept().await.unwrap();
        let mut buffer = [0; 1024];
        let size = connection.read(&mut buffer).await.unwrap();
        assert!(buffer[..size].starts_with(b"GET "));
        assert!(matches!(
            node.center.describe(&stream("in")).await,
            Err(StreamCenterError::StreamNotFound(_))
        ));
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(21)).await;
        connection
    };
    let (result, _connection) = tokio::join!(
        Box::pin(pull.run(&node.center, CancellationToken::new())),
        stall
    );
    tokio::time::resume();
    assert!(
        matches!(result, Err(RelayError::MediaTimeout(_))),
        "{result:?}"
    );
    node.publish("in").await.close().await.unwrap();
    node.tasks.shutdown().await;
}

#[tokio::test]
async fn cancelled_push_waits_for_an_in_flight_subscription_and_releases_its_only_slot() {
    use media_events::{Consumer, EventKind, MediaEvent};
    use stream_center::{stream_center::CenterLimits, test_support};

    let mut dispatch = media_event_dispatch::Dispatch::new();
    let (tx, mut inbox) = tokio::sync::mpsc::channel(4);
    let loss = dispatch.register([EventKind::Subscription], tx);
    let center = StreamCenter::with_limits(
        observability::ObservabilityHub::noop(),
        CenterLimits {
            subscriptions_per_source: 1,
            ..Default::default()
        },
    )
    .unwrap()
    .with_media_events(dispatch.into_reporter());
    let handle = center.handle();
    let tasks = ServiceTasks::new(center);
    let source = handle
        .publish(PublishRequest::new(PublishProtocol::RTMP, stream("in")))
        .await
        .unwrap();
    let (proxy, mut requests) = test_support::channel();
    let push = Push::try_new(stream("in"), "rtmp://127.0.0.1:1/live/out").unwrap();
    let stop = CancellationToken::new();
    let mut run = Box::pin(push.run(&proxy, stop.clone()));
    assert!(futures::poll!(&mut run).is_pending());
    let request = requests.recv().await.unwrap();
    stop.cancel();
    // No reply yet. The center may already have committed the registration.
    assert!(futures::poll!(&mut run).is_pending());
    test_support::forward(&handle, request).unwrap();
    assert_eq!(
        handle
            .describe(&stream("in"))
            .await
            .unwrap()
            .subscriber_count,
        1
    );
    assert_eq!(
        timeout(LIMIT, run).await.unwrap().unwrap().end,
        SessionEnd::Stopped
    );
    let event = inbox.try_recv().unwrap();
    let MediaEvent::Subscribed {
        consumer: Consumer::RelayPush(attempt),
        ..
    } = &*event
    else {
        panic!("expected a standalone push, got {event:?}");
    };
    assert_eq!(attempt.job_revision, None);
    assert_eq!(loss.pending(), 0);
    let next = handle
        .subscribe(SubscribeRequest::current(
            PlayProtocol::RTMP,
            stream("in"),
            Default::default(),
        ))
        .await
        .unwrap();
    next.close().await.unwrap();
    source.close().await.unwrap();
    tasks.shutdown().await;
}

#[tokio::test]
async fn cancelled_pull_releases_a_publication_waiting_in_its_unread_reply() {
    use stream_center::test_support;
    let mut origin = Node::new();
    let local = Node::new();
    let url = origin.serve("rtmp", "in").await;
    let source = origin.publish("in").await;
    let (proxy, mut requests) = test_support::channel();
    let stop = CancellationToken::new();
    let pull = Pull::try_new(&url, stream("copy")).unwrap();
    let mut run = Box::pin(pull.run(&proxy, stop.clone()));
    let exercise = async {
        origin.ready("in").await;
        let command = tokio::select! {
            result=&mut run=>panic!("ended before registration: {result:?}"),
            command=requests.recv()=>command.unwrap(),
        };
        test_support::forward(&local.center, command).unwrap();
        let id = local
            .center
            .describe(&stream("copy"))
            .await
            .unwrap()
            .key()
            .id;
        stop.cancel();
        assert!(futures::poll!(&mut run).is_pending());
        assert_eq!(run.await.unwrap().end, SessionEnd::Stopped);
        let replacement = local.publish("copy").await;
        assert_ne!(replacement.id(), id);
        replacement.close().await.unwrap();
    };
    tokio::select! {
        _=live::feed(&source,AudioSpecificConfig::parse(&[0x11,0x90]).unwrap().into())=>unreachable!(),
        r=timeout(LIMIT,Box::pin(exercise))=>r.unwrap(),
    }
    source.close().await.unwrap();
    tokio::join!(origin.tasks.shutdown(), local.tasks.shutdown());
}
