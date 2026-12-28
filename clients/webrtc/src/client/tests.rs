use std::time::Instant;

use client_utils::{
    auth::ClientAuth,
    errors::ClientUtilsError,
    http::{HttpClient, native::NativeHttp1Backend},
    tap::{TapDir, TapEvent, TapSignalingEvent},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    time::timeout,
};
use url::Url;
use webrtc_proto::{
    ice::{IceAgent, IceAgentConfig},
    negotiate::SessionRole,
    types::IceMode,
};

use super::*;
use crate::errors::{WebRtcClientError, WebRtcTimeout};

#[tokio::test]
async fn gathering_combines_configuration_and_both_discovery_responses() {
    let client = WebRtcClient::new(WebRtcClientConfig {
        ice_servers: vec![IceServerConfig::stun("stun:127.0.0.1:3478")],
        ..Default::default()
    });
    let options =
        IceServerConfig::parse_from_link_headers([r#"<stun:127.0.0.1:3479>; rel="ice-server""#]);
    let post = IceServerConfig::parse_from_link_headers([
        r#"<stun:127.0.0.1:3479>; rel="ice-server", <turn:127.0.0.1:3480>; rel="ice-server"; username="alice"; credential="example""#,
    ]);
    let now = Instant::now();
    let mut ice = IceAgent::new(
        now,
        IceAgentConfig {
            mode: IceMode::Full,
            ..Default::default()
        },
    );
    ice.add_local_host_candidates(&[IpAddr::from([127, 0, 0, 1])], 5000, None);
    client.configure_ice_servers(&mut ice, options, post).await;
    assert!(ice.has_turn_servers());
    let sent = ice.start_gathering(now).transmits;
    assert_eq!(
        sent.iter().map(|tx| tx.dst.port()).collect::<Vec<_>>(),
        [3478, 3479, 3480]
    );
}

#[tokio::test]
async fn relay_only_excludes_stun_from_config_and_discovery() {
    let client = WebRtcClient::new(WebRtcClientConfig {
        transport_policy: IceTransportPolicy::RelayOnly,
        ice_servers: vec![IceServerConfig::stun("stun:127.0.0.1:3478")],
        ..Default::default()
    });
    let now = Instant::now();
    let sockets = webrtc_transport::bind_dual_stack_udp("127.0.0.1".parse().unwrap(), 0).unwrap();
    let mut ice = client.build_initial_ice_agent(
        now,
        webrtc_proto::ice::IceRole::Controlling,
        &[IpAddr::from([127, 0, 0, 1])],
        Some(&sockets),
    );
    client
        .configure_ice_servers(
            &mut ice,
            vec![IceServerConfig::stun("stun:127.0.0.1:3479")],
            vec![IceServerConfig::turn(
                "turn:127.0.0.1:3480",
                "user",
                "example",
            )],
        )
        .await;
    let sent = ice.start_gathering(now).transmits;
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].dst.port(), 3480);
    assert!(ice.local_candidates().next().is_none());
}

/// Read the whole request so closing our HTTP/1.1 connection cannot reset the reply.
async fn read_request(listener: &TcpListener) -> (TcpStream, String) {
    let (mut conn, _) = listener.accept().await.unwrap();
    let mut bytes = Vec::new();
    let mut chunk = [0; 2048];
    loop {
        let n = conn.read(&mut chunk).await.unwrap();
        assert_ne!(n, 0);
        bytes.extend_from_slice(&chunk[..n]);
        if let Some(at) = bytes.windows(4).position(|b| b == b"\r\n\r\n") {
            let head = std::str::from_utf8(&bytes[..at]).unwrap();
            let len = head
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
                .map_or(0, |(_, value)| value.trim().parse::<usize>().unwrap());
            if bytes.len() >= at + 4 + len {
                return (conn, String::from_utf8(bytes).unwrap());
            }
        }
    }
}

async fn request(listener: &TcpListener, reply: &str) -> String {
    request_bytes(listener, reply.as_bytes()).await
}

async fn request_bytes(listener: &TcpListener, reply: &[u8]) -> String {
    let (mut conn, request) = read_request(listener).await;
    conn.write_all(reply).await.unwrap();
    request.lines().next().unwrap().to_owned()
}

const PRIVATE_SDP_MARKER: &str = "PRIVATE_REMOTE_SDP_MARKER";
fn malformed_sdp_response() -> String {
    let body = format!("v=0\r\na=ice-pwd:{PRIVATE_SDP_MARKER}\r\n");
    format!(
        "HTTP/1.1 201 Created\r\nLocation: ./session/1\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}
const DELETE_REPLY: &str = "HTTP/1.1 500 Error\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";
const NO_CONTENT: &str = "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n";

async fn expect_cleanup(listener: &TcpListener, mut stalled: TcpStream) {
    // Start the cancellation deadline only after sending Stop, excluding
    // certificate generation and session setup from the measurement.
    timeout(Duration::from_secs(2), async {
        assert_eq!(
            request(listener, NO_CONTENT).await,
            "DELETE /live/session/1 HTTP/1.1"
        );
        assert_eq!(stalled.read(&mut [0; 1]).await.unwrap(), 0);
    })
    .await
    .expect("Stop did not cancel the stalled request and delete the session");
}

#[derive(Default)]
struct RequestLog {
    methods: Vec<String>,
    created: Option<oneshot::Sender<()>>,
}

impl WireTap for RequestLog {
    const ENABLED: bool = true;

    fn on_event(&mut self, _: Instant, event: TapEvent) {
        match event {
            TapEvent::Signaling(TapSignalingEvent::HttpRawHead {
                direction: TapDir::Tx,
                raw_head,
                ..
            }) => {
                let head = std::str::from_utf8(&raw_head).unwrap();
                self.methods
                    .push(head.split_whitespace().next().unwrap().into());
            }
            TapEvent::Signaling(TapSignalingEvent::HttpRawHead {
                direction: TapDir::Rx,
                status_code: Some(201),
                ..
            }) => {
                if let Some(ready) = self.created.take() {
                    ready.send(()).unwrap();
                }
            }
            _ => {}
        }
    }
}

const LAYER_REL: &str = "urn:ietf:params:whep:ext:core:layer";

fn assert_scope_rejection<V>(result: WebRtcClientResult<V>) {
    assert!(matches!(
        result,
        Err(WebRtcClientError::ClientUtils(
            ClientUtilsError::InvalidUrl(_)
        ))
    ));
}

async fn rejected_targets<B: HttpClientBackend>() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let foreign = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = Url::parse(&format!(
        "http://{}/service/whep",
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let external = format!("http://{}/foreign", foreign.local_addr().unwrap());
    let client = WebRtcClient::<B>::with_backend(WebRtcClientConfig {
        http: HttpClientConfig {
            auth: Some(ClientAuth::Bearer {
                token: "marker".into(),
            }),
            ..Default::default()
        },
        ..Default::default()
    })
    .with_tap(RequestLog::default());
    let scoped = Arc::new(HttpClient::new(client.config.http.clone(), &target).unwrap());
    let send = async {
        // A foreign Location must never become a cleanup target.
        assert_scope_rejection(client.post_sdp_offer(scoped.clone(), &target, None).await);
        // A second field with non-ASCII bytes must not disappear in Hyper.
        // Neither of the competing resources should receive a DELETE.
        assert!(matches!(
            client.post_sdp_offer(scoped.clone(), &target, None).await,
            Err(WebRtcClientError::ClientUtils(
                ClientUtilsError::HttpProtocol(_)
            ))
        ));
        // A valid Location with an invalid Link already has an owner, even
        // when the server withholds the SDP body.
        assert_scope_rejection(client.post_sdp_offer(scoped, &target, None).await);
    };
    let serve = async {
        for fields in [
            format!("Location: {external}"),
            "Location: ./session/2\r\nLocation: ./session/另一条".into(),
            format!(
                "Location: ./session/1\r\nLink: <{external}>; rel=\"{LAYER_REL}\"; title=\"选层\""
            ),
        ] {
            let (mut post, raw) = read_request(&listener).await;
            assert!(raw.starts_with("POST /service/whep "));
            assert!(raw.contains("Bearer marker"));
            post.write_all(
                format!("HTTP/1.1 201 Created\r\n{fields}\r\nContent-Length: 100\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .unwrap();
            assert_eq!(post.read(&mut [0; 1]).await.unwrap(), 0);
        }
        let (mut delete, raw) = read_request(&listener).await;
        assert!(raw.starts_with("DELETE /service/session/1 "));
        assert!(raw.contains("Bearer marker"));
        delete.write_all(NO_CONTENT.as_bytes()).await.unwrap();
    };
    tokio::select! {
        biased;
        _ = foreign.accept() => panic!("foreign resource was contacted"),
        _ = async { tokio::join!(send, serve) } => {}
    }
    assert_eq!(
        client.shared_tap().lock().unwrap().methods,
        ["POST", "POST", "POST", "DELETE"]
    );
}

async fn redirected_resources<B: HttpClientBackend>(explicit_link: bool) {
    const CHALLENGE: &str = "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"x\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let foreign = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = Url::parse(&format!(
        "http://{}/service/whep",
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let cross_origin = format!(
        "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{}/unsafe\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        foreign.local_addr().unwrap()
    );
    let client = WebRtcClient::<B>::with_backend(WebRtcClientConfig {
        http: HttpClientConfig {
            auth: Some(ClientAuth::UsernamePassword {
                username: "viewer".into(),
                password: "secret".into(),
            }),
            ..Default::default()
        },
        preflight_options: true,
        ..Default::default()
    });
    let scoped = Arc::new(HttpClient::new(client.config.http.clone(), &target).unwrap());
    let send = async {
        client.discover_ice_servers(&scoped, &target).await.unwrap();
        let created = client
            .post_sdp_offer(scoped, &target, Some((SessionRole::WhepPlay, "offer")))
            .await
            .unwrap();
        let resource = created.resource;
        assert_scope_rejection(client.patch_sdp_answer(&resource, "answer").await);
        assert!(client.select_whep_layer(&resource, Some("")).await.is_err());
        client
            .select_whep_layer(&resource, Some("auto"))
            .await
            .unwrap();
        client
            .select_whep_layer(&resource, Some("LoW"))
            .await
            .unwrap();
        client.select_whep_layer(&resource, None).await.unwrap();
        resource.close().await;
    };
    let serve = async {
        assert_eq!(
            request(&listener, NO_CONTENT).await,
            "OPTIONS /service/whep HTTP/1.1"
        );
        let redirect = "HTTP/1.1 307 Temporary Redirect\r\nLocation: /v2/offer\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        assert_eq!(
            request(&listener, redirect).await,
            "POST /service/whep HTTP/1.1"
        );
        let (link, control) = if explicit_link {
            (
                format!("Link: <./control?layer=1>; rel=\"{LAYER_REL}\"\r\n"),
                "/v2/control?layer=1",
            )
        } else {
            (String::new(), "/v2/session/1/layer")
        };
        let created = format!(
            "HTTP/1.1 201 Created\r\nLocation: ./session/1?resource=1\r\n{link}ETag: \"tag\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let patch = format!("PATCH {control}");
        let delete = format!("DELETE {control}");
        for (path, payload, reply) in [
            ("POST /v2/offer", "offer", created.as_str()),
            (
                "PATCH /v2/session/1?resource=1",
                "answer",
                cross_origin.as_str(),
            ),
            (patch.as_str(), r#"{"layer":"auto"}"#, NO_CONTENT),
            (patch.as_str(), r#"{"layer":"LoW"}"#, NO_CONTENT),
            (delete.as_str(), "", NO_CONTENT),
            ("DELETE /v2/session/1?resource=1", "", cross_origin.as_str()),
        ] {
            assert_eq!(
                request(&listener, CHALLENGE).await,
                format!("{path} HTTP/1.1")
            );
            let (mut conn, raw) = read_request(&listener).await;
            let (head, body) = raw.split_once("\r\n\r\n").unwrap();
            assert_eq!(head.lines().next().unwrap(), format!("{path} HTTP/1.1"));
            assert!(head.contains("Basic "));
            if payload == "answer" {
                assert!(head.to_ascii_lowercase().contains("if-match: \"tag\""));
            }
            assert_eq!(body, payload);
            conn.write_all(reply.as_bytes()).await.unwrap();
        }
    };
    tokio::select! {
        biased;
        _ = foreign.accept() => panic!("follow-up redirect escaped the initial scope"),
        _ = async { tokio::join!(send, serve) } => {}
    }
}

async fn check_resource_scope<B: HttpClientBackend>() {
    timeout(Duration::from_secs(5), async {
        rejected_targets::<B>().await;
        redirected_resources::<B>(true).await;
        redirected_resources::<B>(false).await;
    })
    .await
    .expect("signaling did not finish");
}

#[tokio::test]
async fn native_signaling_pins_resource_origin_across_exchanges() {
    check_resource_scope::<NativeHttp1Backend>().await;
}

#[cfg(feature = "hyper-client")]
#[tokio::test]
async fn hyper_signaling_pins_resource_origin_across_exchanges() {
    check_resource_scope::<client_utils::http::hyper_backend::HyperHttpBackend>().await;
}

const DESCRIPTION_MODES: [(bool, WhepSignalingMode); 3] = [
    (false, WhepSignalingMode::ClientOffer),
    (false, WhepSignalingMode::ServerOffer),
    (true, WhepSignalingMode::ClientOffer),
];

async fn rejected_description(
    publish: bool,
    mode: WhepSignalingMode,
    reply: &[u8],
) -> WebRtcClientError {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/live/stream", listener.local_addr().unwrap());
    let client = WebRtcClient::new(WebRtcClientConfig {
        whep_mode: mode,
        ..Default::default()
    })
    .with_tap(RequestLog::default());
    let (tx, rx) = mpsc::channel(1);
    let (ctrl, controls) = mpsc::channel(1);
    let session = async {
        if publish {
            client
                .push_with_spec(
                    &url,
                    WhipPublishSpec {
                        video_codec: Some(RtpVideoCodec::Vp8),
                        ..Default::default()
                    },
                    rx,
                    None,
                )
                .await
        } else {
            client.pull(&url, tx, Some(controls)).await
        }
    };
    let http = async {
        assert_eq!(
            request_bytes(&listener, reply).await,
            "POST /live/stream HTTP/1.1"
        );
        assert_eq!(
            request(&listener, DELETE_REPLY).await,
            "DELETE /live/session/1 HTTP/1.1"
        );
    };
    let (result, ()) = timeout(Duration::from_secs(2), async {
        tokio::join!(session, http)
    })
    .await
    .expect("missing resource cleanup");
    let error = result.unwrap_err();
    assert!(matches!(error, WebRtcClientError::InvalidRemoteSdp(_)));
    assert!(
        ctrl.is_closed(),
        "a forwarding task kept the caller's control channel open"
    );
    assert_eq!(
        client.shared_tap().lock().unwrap().methods,
        ["POST", "DELETE"]
    );
    error
}

#[tokio::test]
async fn malformed_offer_or_answer_deletes_the_allocated_resource_and_releases_control() {
    let reply = malformed_sdp_response();
    for (publish, mode) in DESCRIPTION_MODES {
        let error = rejected_description(publish, mode, reply.as_bytes()).await;
        assert!(
            yams_diagnostics::find_source::<webrtc_proto::errors::WebRtcProtoError>(&error)
                .is_some()
        );
        let report = yams_diagnostics::DiagnosticReport::capture(&error);
        assert!(matches!(
            report.frames()[0].operation(),
            "webrtc.answer" | "webrtc.server_offer"
        ));
        assert!(!format!("{error:?} {error} {report}").contains(PRIVATE_SDP_MARKER));
    }
}

#[tokio::test]
async fn conflicting_payloads_preserve_the_cause_and_release_the_created_resource() {
    let sdp = format!("{VIDEO_SDP}a=fmtp:96 x={PRIVATE_SDP_MARKER}\r\na=fmtp:96 x=other\r\n");
    let reply = signaling_response("201 Created\r\nLocation: ./session/1", sdp.as_bytes());
    for (publish, mode) in DESCRIPTION_MODES {
        let error = rejected_description(publish, mode, &reply).await;
        assert!(matches!(
            yams_diagnostics::find_source::<sdp_formats::errors::SDPError>(&error),
            Some(sdp_formats::errors::SDPError::ConflictingPayload {
                attribute: "fmtp",
                payload_type: 96,
            })
        ));
        let report = yams_diagnostics::DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "sdp.payload_conflict");
        let (operation, file) = match mode {
            WhepSignalingMode::ClientOffer => ("webrtc.answer", "answer.rs"),
            WhepSignalingMode::ServerOffer => ("webrtc.server_offer", "respond.rs"),
        };
        assert_eq!(report.frames()[0].operation(), operation);
        assert_eq!(report.frames()[1].operation(), "webrtc.rtp_payloads");
        assert!(report.frames()[1].location().file().ends_with(file));
        assert!(!format!("{error:?} {error} {report}").contains(PRIVATE_SDP_MARKER));
    }
}

fn assert_invalid_utf8(error: &WebRtcClientError, kind: &str, offset: usize) {
    let cause = yams_diagnostics::find_source::<std::str::Utf8Error>(error).unwrap();
    assert_eq!(cause.valid_up_to(), offset);
    let report = yams_diagnostics::DiagnosticReport::capture(error);
    assert_eq!(report.code(), "webrtc.invalid_utf8");
    assert_eq!(report.frames()[0].operation(), "webrtc.decode_sdp");
    let text = report.to_string();
    assert!(text.contains(&format!("kind={kind}")));
    assert!(text.contains(&format!("byte_offset={offset}")));
    assert!(!format!("{error:?} {error} {text}").contains(PRIVATE_SDP_MARKER));
}

#[tokio::test]
async fn invalid_utf8_cannot_be_repaired_into_an_offer_or_answer() {
    // The session name is free text. Lossy decoding would accept this
    // otherwise valid offer and send a PATCH before detecting any problem.
    let mut body = VIDEO_SDP
        .replace("s=-", &format!("s={PRIVATE_SDP_MARKER}!"))
        .into_bytes();
    let offset = body.iter().position(|&byte| byte == b'!').unwrap();
    body[offset] = 0xff;
    let reply = signaling_response("201 Created\r\nLocation: ./session/1", &body);
    for (publish, mode) in DESCRIPTION_MODES {
        let error = rejected_description(publish, mode, &reply).await;
        let kind = match (publish, mode) {
            (true, _) => "whip-answer",
            (false, WhepSignalingMode::ClientOffer) => "whep-answer",
            (false, WhepSignalingMode::ServerOffer) => "whep-server-offer",
        };
        assert_invalid_utf8(&error, kind, offset);
    }
}

#[tokio::test]
async fn stop_interrupts_whip_codec_probing_before_any_media_arrives() {
    let (_tx, frames) = mpsc::channel(1);
    let (ctrl, controls) = mpsc::channel(1);
    ctrl.send(ClientControl::Stop).await.unwrap();
    let report = timeout(
        Duration::from_secs(1),
        WebRtcClient::default().push("http://127.0.0.1:9/whip", frames, Some(controls)),
    )
    .await
    .expect("stop did not interrupt the pending probe")
    .unwrap();
    assert_eq!(report, WebRtcSessionReport::default());
}

#[tokio::test]
async fn cancelling_after_location_before_body_collection_still_deletes() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = Url::parse(&format!(
        "http://{}/live/stream",
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let client = WebRtcClient::default();
    let (started, ready) = tokio::sync::oneshot::channel();
    let session = tokio::spawn(async move {
        let http = Arc::new(HttpClient::new(client.config.http.clone(), &target).unwrap());
        let created = client.post_sdp_offer(http, &target, None).await.unwrap();
        started.send(()).unwrap();
        std::future::pending::<()>().await;
        drop(created);
    });
    timeout(Duration::from_secs(2), async {
        assert_eq!(
            request(&listener, &malformed_sdp_response()).await,
            "POST /live/stream HTTP/1.1"
        );
        ready.await.unwrap();
        session.abort();
        assert!(session.await.unwrap_err().is_cancelled());
        assert_eq!(
            request(&listener, DELETE_REPLY).await,
            "DELETE /live/session/1 HTTP/1.1"
        );
    })
    .await
    .expect("dropping the WHIP/WHEP task leaked its server resource");
}

#[tokio::test]
async fn whip_signaling_deadline_cleans_up_a_resource_with_an_unfinished_answer() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/live/stream", listener.local_addr().unwrap());
    let mut config = WebRtcClientConfig::default();
    config.http.connect_timeout = Duration::from_secs(1);
    let client = WebRtcClient::<NativeHttp1Backend>::with_backend(config);
    let (_tx, rx) = mpsc::channel(1);
    let spec = WhipPublishSpec {
        video_codec: Some(RtpVideoCodec::Vp8),
        ..Default::default()
    };
    let server = async {
        let (mut post, request_head) = read_request(&listener).await;
        assert!(request_head.starts_with("POST /live/stream "));
        post.write_all(
            b"HTTP/1.1 201 Created\r\nLocation: ./session/1\r\nContent-Length: 100\r\n\r\nv=0\r\n",
        )
        .await
        .unwrap();
        assert_eq!(
            request(&listener, NO_CONTENT).await,
            "DELETE /live/session/1 HTTP/1.1"
        );
    };
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(client.push_with_spec(&url, spec, rx, None), server)
    })
    .await
    .expect("an incomplete answer leaked the resource");
    assert!(
        matches!(
            result,
            Err(WebRtcClientError::Timeout(WebRtcTimeout::Signaling))
        ),
        "{result:?}"
    );
}

#[tokio::test]
async fn stop_cancels_a_stalled_sdp_body_and_deletes_once() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/live/stream", listener.local_addr().unwrap());
    // The native backend reports parsed headers inline. By the time the
    // joined mock wakes up, the client has already started collecting SDP.
    let (created, ready) = oneshot::channel();
    let client =
        WebRtcClient::<NativeHttp1Backend>::with_backend(Default::default()).with_tap(RequestLog {
            created: Some(created),
            ..Default::default()
        });
    let (ctrl, controls) = mpsc::channel(1);
    let http = async {
        let (mut post, raw) = read_request(&listener).await;
        assert_eq!(raw.lines().next().unwrap(), "POST /live/stream HTTP/1.1");
        let partial =
            "HTTP/1.1 201 Created\r\nLocation: ./session/1\r\nContent-Length: 100\r\n\r\nv=0\r\n";
        post.write_all(partial.as_bytes()).await.unwrap();
        ready.await.unwrap();
        ctrl.send(ClientControl::Stop).await.unwrap();
        expect_cleanup(&listener, post).await;
    };
    let (frames, _rx) = mpsc::channel(1);
    let session = client.pull(&url, frames, Some(controls));
    let (result, ()) = timeout(Duration::from_secs(8), async {
        tokio::join!(session, http)
    })
    .await
    .expect("Stop waited for the rest of the SDP body");
    result.unwrap();
    assert_eq!(
        client.shared_tap().lock().unwrap().methods,
        ["POST", "DELETE"]
    );
}

const VIDEO_SDP: &str = concat!(
    "v=0\r\no=- 12345 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n",
    "a=group:BUNDLE 0\r\na=ice-ufrag:test\r\na=ice-pwd:testPassword12345678901234\r\n",
    "a=fingerprint:sha-256 BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA\r\n",
    "a=setup:active\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\nc=IN IP4 0.0.0.0\r\n",
    "a=mid:0\r\na=sendonly\r\na=rtpmap:96 H264/90000\r\n",
);

fn signaling_response(status_and_headers: &str, body: &[u8]) -> Vec<u8> {
    let mut reply = format!(
        "HTTP/1.1 {status_and_headers}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    reply.extend_from_slice(body);
    reply
}

fn created_video() -> Vec<u8> {
    signaling_response(
        "201 Created\r\nLocation: ./session/1\r\nETag: \"initial\"",
        VIDEO_SDP.as_bytes(),
    )
}

fn assert_ice_patch(raw: &str, expected: Option<&str>) {
    let (headers, _) = raw.split_once("\r\n\r\n").unwrap();
    assert_eq!(
        headers.lines().next().unwrap(),
        "PATCH /live/session/1 HTTP/1.1"
    );
    let matches: Vec<_> = headers
        .lines()
        .filter_map(|line| line.split_once(':'))
        .filter(|(name, _)| name.eq_ignore_ascii_case("If-Match"))
        .map(|(_, value)| value.trim())
        .collect();
    assert_eq!(matches.as_slice(), expected.as_slice());
}

const RESTART_ANSWER: &str =
    "a=ice-ufrag:next\r\na=ice-pwd:nextPassword12345678901234\r\na=mid:0\r\n";
const RESTART_OK: &str = "200 OK\r\nContent-Type: application/trickle-ice-sdpfrag";

#[tokio::test]
async fn ice_patch_uses_a_wildcard_only_for_restart_and_rotates_the_trickle_tag() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = Url::parse(&format!(
        "http://{}/live/stream",
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let client = WebRtcClient::default();
    let http = Arc::new(HttpClient::new(client.config.http.clone(), &target).unwrap());
    for role in [SessionRole::WhipPublish, SessionRole::WhepPlay] {
        for tagged in [true, false] {
            let send = async {
                let mut resource = client
                    .post_sdp_offer(http.clone(), &target, Some((role, "offer")))
                    .await
                    .unwrap()
                    .resource;
                client
                    .send_trickle_sdpfrag(&resource, "candidates")
                    .await
                    .unwrap();
                if tagged {
                    client
                        .exchange_ice_restart_http(&mut resource, "restart".into())
                        .await
                        .unwrap();
                    client
                        .send_trickle_sdpfrag(&resource, "candidates")
                        .await
                        .unwrap();
                }
                resource.close().await;
            };
            let serve = async {
                let created = if tagged {
                    created_video()
                } else {
                    // A Trickle-only endpoint need not advertise ICE restarts.
                    signaling_response("201 Created\r\nLocation: ./session/1", VIDEO_SDP.as_bytes())
                };
                assert_eq!(
                    request_bytes(&listener, &created).await,
                    "POST /live/stream HTTP/1.1"
                );
                let (mut conn, first) = read_request(&listener).await;
                assert_ice_patch(&first, tagged.then_some(r#""initial""#));
                conn.write_all(NO_CONTENT.as_bytes()).await.unwrap();
                drop(conn);
                if tagged {
                    let (mut conn, restart) = read_request(&listener).await;
                    assert_ice_patch(&restart, Some("*"));
                    conn.write_all(&signaling_response(
                        &format!("{RESTART_OK}\r\nETag: \"Initial,Next\""),
                        RESTART_ANSWER.as_bytes(),
                    ))
                    .await
                    .unwrap();
                    drop(conn);
                    let (mut conn, next) = read_request(&listener).await;
                    assert_ice_patch(&next, Some(r#""Initial,Next""#));
                    conn.write_all(NO_CONTENT.as_bytes()).await.unwrap();
                }
                assert_eq!(
                    request(&listener, NO_CONTENT).await,
                    "DELETE /live/session/1 HTTP/1.1"
                );
            };
            timeout(Duration::from_secs(3), async { tokio::join!(send, serve) })
                .await
                .unwrap();
        }
    }
}

#[tokio::test]
async fn ice_patch_invalid_initial_validators_preserve_authenticated_cleanup() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = Url::parse(&format!("http://{}/whep", listener.local_addr().unwrap())).unwrap();
    let token = "T".repeat(43);
    for invalid in ["W/\"PRIVATE\"", "\"PRIVATE\"\r\nETag: \"second\""] {
        let client = WebRtcClient::default().with_tap(RequestLog::default());
        let http = Arc::new(HttpClient::new(client.config.http.clone(), &target).unwrap());
        let send = async {
            let result = client.post_sdp_offer(http, &target, None).await;
            let Err(WebRtcClientError::Protocol(reason)) = result else {
                panic!("initial ETag must be unique and strong")
            };
            assert!(!reason.contains("PRIVATE"));
        };
        let serve = async {
            let reply = signaling_response(
                &format!(
                    "201 Created\r\nLocation: /session\r\nWHEP-Resource-Token: {token}\r\nETag: {invalid}"
                ),
                VIDEO_SDP.as_bytes(),
            );
            assert_eq!(
                request_bytes(&listener, &reply).await,
                "POST /whep HTTP/1.1"
            );
            let (mut conn, delete) = read_request(&listener).await;
            assert!(delete.starts_with("DELETE /session HTTP/1.1"));
            assert!(
                delete.lines().any(
                    |line| line.eq_ignore_ascii_case(&format!("Authorization: Bearer {token}"))
                )
            );
            assert!(!delete.to_ascii_lowercase().contains("if-match:"));
            conn.write_all(NO_CONTENT.as_bytes()).await.unwrap();
        };
        timeout(Duration::from_secs(3), async { tokio::join!(send, serve) })
            .await
            .unwrap();
        assert_eq!(
            client.shared_tap().lock().unwrap().methods,
            ["POST", "DELETE"]
        );
    }
}

#[tokio::test]
async fn ice_patch_rejects_invalid_restart_responses_without_replacing_the_tag() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = Url::parse(&format!(
        "http://{}/live/stream",
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let client = WebRtcClient::default();
    let http = Arc::new(HttpClient::new(client.config.http.clone(), &target).unwrap());
    let replies = [
        RESTART_OK.to_owned(),
        format!("{RESTART_OK}\r\nETag: initial"),
        format!("{RESTART_OK}\r\nETag: \"initial\""),
        format!("{RESTART_OK}\r\nETag: W/\"weak\""),
        format!("{RESTART_OK}\r\nETag: \"a\", \"b\""),
        format!("{RESTART_OK}\r\nETag: \"a\"\r\nETag: \"b\""),
        "202 Accepted\r\nContent-Type: application/trickle-ice-sdpfrag\r\nETag: \"next\"".into(),
        "200 OK\r\nContent-Type: application/sdp\r\nETag: \"next\"".into(),
    ];
    let send = async {
        let mut resource = client
            .post_sdp_offer(http, &target, Some((SessionRole::WhipPublish, "offer")))
            .await
            .unwrap()
            .resource;
        for _ in &replies {
            assert!(matches!(
                client
                    .exchange_ice_restart_http(&mut resource, "restart".into())
                    .await,
                Err(WebRtcClientError::Protocol(_))
            ));
        }
        for _ in 0..2 {
            assert!(matches!(
                client.send_trickle_sdpfrag(&resource, "trickle").await,
                Err(WebRtcClientError::Protocol(_))
            ));
        }
        resource.close().await;
    };
    let serve = async {
        request_bytes(&listener, &created_video()).await;
        for reply in &replies {
            request_bytes(
                &listener,
                &signaling_response(reply, RESTART_ANSWER.as_bytes()),
            )
            .await;
        }
        for status in ["204 No Content\r\nETag: \"unexpected\"", "200 OK"] {
            let (mut conn, raw) = read_request(&listener).await;
            assert_ice_patch(&raw, Some(r#""initial""#));
            conn.write_all(&signaling_response(status, &[]))
                .await
                .unwrap();
        }
        assert_eq!(
            request(&listener, NO_CONTENT).await,
            "DELETE /live/session/1 HTTP/1.1"
        );
    };
    timeout(Duration::from_secs(3), async { tokio::join!(send, serve) })
        .await
        .unwrap();
}

async fn rejected_restart(reply: &[u8]) -> WebRtcClientError {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/live/stream", listener.local_addr().unwrap());
    let created = created_video();
    let http = async {
        assert_eq!(
            request_bytes(&listener, &created).await,
            "POST /live/stream HTTP/1.1"
        );
        assert_eq!(
            request_bytes(&listener, reply).await,
            "PATCH /live/session/1 HTTP/1.1"
        );
        assert_eq!(
            request(&listener, NO_CONTENT).await,
            "DELETE /live/session/1 HTTP/1.1"
        );
    };
    let client = WebRtcClient::new(WebRtcClientConfig {
        want_audio: false,
        ..Default::default()
    })
    .with_tap(RequestLog::default());
    let (ctrl, controls) = mpsc::channel(1);
    ctrl.send(WebRtcControl::IceRestart).await.unwrap();
    let mut sink = TokioMpscMediaSink::new(mpsc::channel(1).0);
    let session = client.pull_with_webrtc_control(&url, &mut sink, Some(controls));
    let (result, ()) = timeout(Duration::from_secs(2), async {
        tokio::join!(session, http)
    })
    .await
    .expect("ICE restart left the session waiting for remote credentials");
    assert_eq!(
        client.shared_tap().lock().unwrap().methods,
        ["POST", "PATCH", "DELETE"]
    );
    result.unwrap_err()
}

#[tokio::test]
async fn empty_restart_reply_stops_the_session_and_deletes_the_resource() {
    let error = rejected_restart(NO_CONTENT.as_bytes()).await;
    assert!(matches!(error, WebRtcClientError::Protocol(_)), "{error:?}");
}

#[tokio::test]
async fn invalid_utf8_restart_reply_fails_before_installing_remote_credentials() {
    let prefix = format!("a=ice-ufrag:next\r\na=ice-pwd:{PRIVATE_SDP_MARKER}");
    let mut body = prefix.as_bytes().to_vec();
    body.extend_from_slice(b"\xff\r\na=mid:0\r\n");
    let reply = signaling_response(&format!("{RESTART_OK}\r\nETag: \"next\""), &body);
    let error = rejected_restart(&reply).await;
    assert!(matches!(
        error,
        WebRtcClientError::InvalidIceRestartFragment(_)
    ));
    assert_invalid_utf8(&error, "ice-restart-response", prefix.len());
}

#[tokio::test]
async fn stop_cancels_a_stalled_restart_patch_and_deletes_once() {
    use webrtc_formats::sdp_extension::rfc8840::TrickleIceSdpFrag;

    async fn restart(listener: &TcpListener) -> (TcpStream, String) {
        let (conn, raw) = read_request(listener).await;
        assert_ice_patch(&raw, Some("*"));
        let (_, body) = raw.split_once("\r\n\r\n").unwrap();
        let frag = TrickleIceSdpFrag::parse(body).unwrap();
        (
            conn,
            frag.credentials
                .media
                .ice_ufrag
                .expect("missing local restart credentials"),
        )
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/live/stream", listener.local_addr().unwrap());
    let client = WebRtcClient::new(WebRtcClientConfig {
        want_audio: false,
        ..Default::default()
    })
    .with_tap(RequestLog::default());
    let (ctrl, controls) = mpsc::channel(4);
    let http = async {
        assert_eq!(
            request_bytes(&listener, &created_video()).await,
            "POST /live/stream HTTP/1.1"
        );
        ctrl.send(WebRtcControl::IceRestart).await.unwrap();
        let (mut first, first_ufrag) = restart(&listener).await;
        // Both restarts require a wildcard, even after the first tag rotates.
        ctrl.send(WebRtcControl::IceRestart).await.unwrap();
        let reply = signaling_response(
            &format!("{RESTART_OK}\r\nETag: \"next\""),
            RESTART_ANSWER.as_bytes(),
        );
        first.write_all(&reply).await.unwrap();
        drop(first);
        let (blocked, second_ufrag) = restart(&listener).await;
        assert_ne!(first_ufrag, second_ufrag);

        // Hold the socket open with no response until Stop retires the request.
        ctrl.send(WebRtcControl::Client(ClientControl::Stop))
            .await
            .unwrap();
        expect_cleanup(&listener, blocked).await;
    };
    let (frames, _rx) = mpsc::channel(1);
    let mut sink = TokioMpscMediaSink::new(frames);
    let session = client.pull_with_webrtc_control(&url, &mut sink, Some(controls));
    let (result, ()) = timeout(Duration::from_secs(8), async {
        tokio::join!(session, http)
    })
    .await
    .expect("Stop did not interrupt a pending ICE restart PATCH");
    let report = result.unwrap();
    assert_eq!(report.ice_restarts_started, 2);
    assert_eq!(report.ice_restarts, 1, "the second PATCH was cancelled");
    assert_eq!(report.ice_restarts_renominated, 0);
    assert_eq!(report.ice_restarts_video_delivered, 0);
    assert_eq!(
        client.shared_tap().lock().unwrap().methods,
        ["POST", "PATCH", "PATCH", "DELETE"]
    );
}

#[tokio::test]
async fn whep_uses_the_resource_proof_for_controls_and_cleanup_only() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = Url::parse(&format!("http://{}/whep", listener.local_addr().unwrap())).unwrap();
    let token = "A".repeat(43);
    let send = async {
        let client = WebRtcClient::default();
        let http = Arc::new(HttpClient::new(client.config.http.clone(), &target).unwrap());
        for offer in [
            None,
            Some((SessionRole::WhepPlay, "offer")),
            Some((SessionRole::WhipPublish, "offer")),
        ] {
            let resource = client
                .post_sdp_offer(http.clone(), &target, offer)
                .await
                .unwrap()
                .resource;
            assert!(http.config().auth.is_none());
            if offer.is_none() {
                client.patch_sdp_answer(&resource, "answer").await.unwrap();
            }
            if !matches!(offer, Some((SessionRole::WhipPublish, _))) {
                client
                    .select_whep_layer(&resource, Some("l"))
                    .await
                    .unwrap();
                client.select_whep_layer(&resource, None).await.unwrap();
            }
            resource.close().await;
        }
    };
    let receive = async {
        let reply = format!(
            "HTTP/1.1 201 Created\r\nLocation: /owned\r\nWHEP-Resource-Token: {token}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        // Both WHEP offer modes use the proof. A WHIP response cannot install one.
        for (expected, authorized) in [
            ("POST /whep ", false),
            ("PATCH /owned ", true),
            ("PATCH /owned/layer ", true),
            ("DELETE /owned/layer ", true),
            ("DELETE /owned ", true),
            ("POST /whep ", false),
            ("PATCH /owned/layer ", true),
            ("DELETE /owned/layer ", true),
            ("DELETE /owned ", true),
            ("POST /whep ", false),
            ("DELETE /owned ", false),
        ] {
            let (mut conn, req) = read_request(&listener).await;
            assert!(req.starts_with(expected));
            if authorized {
                assert!(req.lines().any(|line| {
                    line.eq_ignore_ascii_case(&format!("Authorization: Bearer {token}"))
                }));
            } else {
                assert!(!req.to_lowercase().contains("authorization:"));
            }
            let response = if expected.starts_with("POST") {
                reply.as_str()
            } else {
                NO_CONTENT
            };
            conn.write_all(response.as_bytes()).await.unwrap();
        }
    };
    timeout(Duration::from_secs(5), async {
        tokio::join!(send, receive);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn whip_passive_dtls_stalled_after_stun_establishment_times_out_and_deletes_resource() {
    use tokio::net::UdpSocket;
    use webrtc_proto::transport::TransportId;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let srv_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let srv_udp_addr = srv_udp.local_addr().unwrap();
    let url = format!(
        "http://{}/whip/live/passive-dtls",
        listener.local_addr().unwrap()
    );

    let client = WebRtcClient::new(WebRtcClientConfig {
        transport_policy: IceTransportPolicy::UdpOnly,
        trickle_ice: false,
        ice_timeout: Duration::from_millis(750),
        ..Default::default()
    })
    .with_tap(RequestLog::default());

    let server = async {
        let (mut post, raw) = read_request(&listener).await;
        let (_, offer_sdp) = raw.split_once("\r\n\r\n").unwrap();
        let cli_ufrag = offer_sdp
            .lines()
            .find_map(|l| l.trim().strip_prefix("a=ice-ufrag:"))
            .unwrap()
            .to_owned();
        let cli_pwd = offer_sdp
            .lines()
            .find_map(|l| l.trim().strip_prefix("a=ice-pwd:"))
            .unwrap()
            .to_owned();

        let now = Instant::now();
        let mut srv_ice = IceAgent::new(
            now,
            IceAgentConfig {
                mode: IceMode::Lite,
                ..Default::default()
            },
        );
        srv_ice.set_remote_credentials(cli_ufrag, cli_pwd);
        srv_ice.add_local_host_candidates(&[srv_udp_addr.ip()], srv_udp_addr.port(), None);

        let pt = RtpVideoCodec::Vp8.default_payload_type();
        let answer = format!(
            "v=0\r\no=- 12345 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n\
             a=group:BUNDLE 0\r\na=ice-lite\r\n\
             a=ice-ufrag:{}\r\na=ice-pwd:{}\r\n\
             a=fingerprint:sha-256 BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA\r\n\
             a=setup:active\r\nm=video {} UDP/TLS/RTP/SAVPF {pt}\r\nc=IN IP4 127.0.0.1\r\n\
             a=mid:0\r\na=recvonly\r\na=rtpmap:{pt} VP8/90000\r\n\
             a=candidate:1 1 udp 2130706431 127.0.0.1 {} typ host\r\n",
            srv_ice.local_ufrag(),
            srv_ice.local_pwd(),
            srv_udp_addr.port(),
            srv_udp_addr.port(),
        );
        let reply = format!(
            "HTTP/1.1 201 Created\r\nLocation: ./session/1\r\nContent-Type: application/sdp\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{answer}",
            answer.len()
        );
        post.write_all(reply.as_bytes()).await.unwrap();
        drop(post);

        // Answer STUN Binding checks so ICE nominates the UDP pair, but never send DTLS ClientHello.
        let mut buf = [0u8; 2048];
        tokio::select! {
            _ = async {
                loop {
                    if let Ok((n, peer)) = srv_udp.recv_from(&mut buf).await {
                        let out = srv_ice.handle_packet(Instant::now(), TransportId::UdpV4, peer, &buf[..n]);
                        for tx in out.poll.transmits {
                            let _ = srv_udp.send_to(&tx.bytes, tx.dst).await;
                        }
                    }
                }
            } => unreachable!(),
            del = request(&listener, NO_CONTENT) => {
                assert_eq!(del, "DELETE /whip/live/session/1 HTTP/1.1");
            }
        }
    };

    let (_tx, rx) = mpsc::channel(1);
    let spec = WhipPublishSpec {
        video_codec: Some(RtpVideoCodec::Vp8),
        ..Default::default()
    };
    let (result, ()) = timeout(Duration::from_secs(3), async {
        tokio::join!(client.push_with_spec(&url, spec, rx, None), server)
    })
    .await
    .expect("passive DTLS stall hung the WHIP client");
    assert!(
        matches!(
            result,
            Err(WebRtcClientError::Timeout(WebRtcTimeout::DtlsHandshake))
        ),
        "expected DTLS handshake timeout, got {result:?}"
    );
    assert_eq!(
        client.shared_tap().lock().unwrap().methods,
        ["POST", "DELETE"]
    );
}

#[test]
fn top_level_session_futures_stay_bounded_for_debug_stacks() {
    const MAX_BYTES: usize = 16 * 1024;
    const WHEP: &str = "http://127.0.0.1:9/whep";
    const WHIP: &str = "http://127.0.0.1:9/whip";
    fn check(name: &str, session: impl std::future::Future) {
        let size = std::mem::size_of_val(&session);
        assert!(
            size <= MAX_BYTES,
            "WebRtcClient::{name} future is {size} bytes (limit {MAX_BYTES})"
        );
    }
    let client = WebRtcClient::default();
    let (tx, rx) = mpsc::channel(1);
    let mut sink = client_utils::sink::TokioMpscMediaSink::new(tx.clone());
    let spec = WhipPublishSpec {
        video_codec: Some(RtpVideoCodec::Vp8),
        ..Default::default()
    };

    check("pull", client.pull(WHEP, tx, None));
    check(
        "pull_into_sink",
        client.pull_into_sink(WHEP, &mut sink, None),
    );
    check(
        "pull_with_webrtc_control",
        client.pull_with_webrtc_control(WHEP, &mut sink, None),
    );
    check(
        "pull_with_feedback",
        client.pull_with_feedback(WHEP, &mut sink, None, WhepPlaybackFeedback::default()),
    );
    check(
        "push_with_spec",
        client.push_with_spec(WHIP, spec, rx, None),
    );
    let (_, rx2) = mpsc::channel(1);
    check("push", client.push(WHIP, rx2, None));
    let (_, rx3) = mpsc::channel(1);
    check(
        "push_with_probe",
        client.push_with_probe::<WebRtcControl>(WHIP, rx3, None, WhipProbe::default()),
    );
}
