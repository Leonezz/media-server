use std::time::Duration;

use futures::{SinkExt, StreamExt};
use iana_formats::media_types::MIME_APPLICATION_SDP;
use rtp_formats::{header::RtpHeader, packet::RtpTrivialPacket};
use rtsp_formats::{
    RtspMessage, RtspMessageFramed,
    consts::version::RtspVersion,
    consts::{methods::RtspMethod, status::RtspStatus},
    header::RtspHeader,
    interleaved::RtspInterleavedPacket,
    request::RtspRequest,
    response::RtspResponse,
};
use stream_center::{
    errors::StreamCenterError,
    events::{Publication, PublishRequest},
    stream_center::StreamCenter,
    stream_source::PublishProtocol,
    test_support::{self, StreamCenterEvent},
};
use stream_types::StreamIdentifier;
use tokio::io::DuplexStream;
use tokio_util::{bytes::Bytes, codec::Framed};
use wire_codec::{WireDecode, WireEncode};

use super::*;
use crate::middleware::response_header_appender::ResponseHeaderAppender;

mod preferences;

const TEST_SPS: &[u8] = &[
    0x67, 0x42, 0x00, 0x29, 0xe3, 0x50, 0x14, 0x07, 0xb6, 0x02, 0xdc, 0x04, 0x04, 0x06, 0x90, 0x78,
    0x91, 0x15,
];
const TEST_PPS: &[u8] = &[0x68, 0xce, 0x3c, 0x80];
const TEST_SDP: &str = "v=0\r\n\
o=- 0 0 IN IP4 127.0.0.1\r\n\
s=No Name\r\n\
c=IN IP4 127.0.0.1\r\n\
t=0 0\r\n\
m=video 0 RTP/AVP 96\r\n\
a=rtpmap:96 H264/90000\r\n\
a=fmtp:96 packetization-mode=1; sprop-parameter-sets=Z0IAKeNQFAe2AtwEBAaQeJEV,aM48gA==\r\n\
a=control:streamid=0\r\n";

fn spawn_stream_center() -> StreamCenterHandle {
    let mut center = StreamCenter::new();
    let tx = center.handle();
    tokio::spawn(async move {
        let _ = center.run().await;
    });
    tx
}

fn spawn_rtsp_session(
    stream_center_tx: StreamCenterHandle,
) -> Framed<DuplexStream, RtspMessageFramed> {
    spawn_authenticated_session(stream_center_tx, noop_auth_middleware())
}

fn spawn_authenticated_session(
    stream_center_tx: StreamCenterHandle,
    auth: SharedAuthMiddleware,
) -> Framed<DuplexStream, RtspMessageFramed> {
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let mut session = RtspSession::new(
        stream_center_tx,
        server_io,
        "127.0.0.1:50000".parse().unwrap(),
    )
    .with_auth(auth)
    .with_middleware(Box::new(ResponseHeaderAppender));

    tokio::spawn(async move {
        let _ = session.run().await;
    });

    Framed::new(client_io, RtspMessageFramed)
}

async fn send_and_recv_response(
    client: &mut Framed<DuplexStream, RtspMessageFramed>,
    req: RtspRequest,
) -> RtspResponse {
    client.send(RtspMessage::Request(req)).await.unwrap();
    loop {
        match tokio::time::timeout(Duration::from_secs(3), client.next())
            .await
            .expect("timed out waiting for RTSP response")
            .expect("RTSP stream closed unexpectedly")
            .expect("RTSP decode error")
        {
            RtspMessage::Response(res) => return res,
            RtspMessage::Interleaved(_) => continue,
            other => panic!("unexpected RTSP message: {:?}", other),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tcp_interleaved_publish_and_play_end_to_end() {
    let stream_center_tx = spawn_stream_center();

    // 1. Publisher connects and publishes via ANNOUNCE + SETUP (RTP/AVP/TCP) + RECORD
    let mut pub_client = spawn_rtsp_session(stream_center_tx.clone());

    let announce = RtspRequest::builder()
        .method(RtspMethod::Announce)
        .uri("rtsp://127.0.0.1:8554/live/tcp_test".parse().unwrap())
        .version(RtspVersion::V1)
        .header(RtspHeader::CSeq, "1")
        .header(RtspHeader::ContentType, MIME_APPLICATION_SDP)
        .body(TEST_SDP.to_owned())
        .build()
        .unwrap();
    let res = send_and_recv_response(&mut pub_client, announce).await;
    assert_eq!(res.status(), RtspStatus::OK);

    let pub_setup = RtspRequest::builder()
        .method(RtspMethod::Setup)
        .uri(
            "rtsp://127.0.0.1:8554/live/tcp_test/streamid=0"
                .parse()
                .unwrap(),
        )
        .version(RtspVersion::V1)
        .header(RtspHeader::CSeq, "2")
        .header(RtspHeader::Transport, "RTP/AVP/TCP;unicast;mode=record")
        .build()
        .unwrap();
    let res = send_and_recv_response(&mut pub_client, pub_setup).await;
    assert_eq!(res.status(), RtspStatus::OK);
    let pub_transport = res.headers().transport().expect("missing Transport header");
    assert!(pub_transport.profile.unwrap().is_tcp());
    assert_eq!(pub_transport.interleaved, Some((0, 1)));
    assert!(pub_transport.server_port.is_none());

    let pub_session_id = res
        .headers()
        .get_unique(RtspHeader::Session)
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();

    let record = RtspRequest::builder()
        .method(RtspMethod::Record)
        .uri("rtsp://127.0.0.1:8554/live/tcp_test".parse().unwrap())
        .version(RtspVersion::V1)
        .header(RtspHeader::CSeq, "3")
        .header(RtspHeader::Session, &pub_session_id)
        .build()
        .unwrap();
    let res = send_and_recv_response(&mut pub_client, record).await;
    assert_eq!(res.status(), RtspStatus::OK);

    let idr_nalu = vec![0x65, 0x88, 0x84, 0x00, 0x33, 0xff];
    for seq in 1u16..=55 {
        let pkt = RtpTrivialPacket {
            header: RtpHeader {
                version: 2,
                padding: false,
                extension: false,
                csrc_count: 0,
                marker: true,
                payload_type: 96,
                sequence_number: seq,
                timestamp: 90000 + (seq as u32) * 9000,
                ssrc: 0x11223344,
                csrc_list: vec![],
                header_extension: None,
            },
            payload: Bytes::from(if seq == 1 {
                TEST_SPS.to_vec()
            } else if seq == 2 {
                TEST_PPS.to_vec()
            } else {
                idr_nalu.clone()
            }),
        };
        let rtp_bytes = pkt.encode_to_bytes().unwrap();
        pub_client
            .send(RtspMessage::Interleaved(RtspInterleavedPacket {
                channel_id: 0,
                payload: rtp_bytes,
            }))
            .await
            .unwrap();
    }

    let id = StreamIdentifier::new("live".into(), "tcp_test".into()).unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while stream_center_tx
            .describe(&id)
            .await
            .unwrap()
            .video_config
            .is_none()
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("publisher video config");

    // 2. Player connects and plays via DESCRIBE + SETUP (RTP/AVP/TCP;unicast;interleaved=0-1) + PLAY
    let mut play_client = spawn_rtsp_session(stream_center_tx);

    let describe = RtspRequest::builder()
        .method(RtspMethod::Describe)
        .uri("rtsp://127.0.0.1:8554/live/tcp_test".parse().unwrap())
        .version(RtspVersion::V1)
        .header(RtspHeader::CSeq, "1")
        .header(RtspHeader::Accept, MIME_APPLICATION_SDP)
        .build()
        .unwrap();
    let res = send_and_recv_response(&mut play_client, describe).await;
    assert_eq!(res.status(), RtspStatus::OK);
    assert!(res.body().as_ref().unwrap().contains("control=video"));

    let play_setup = RtspRequest::builder()
        .method(RtspMethod::Setup)
        .uri(
            "rtsp://127.0.0.1:8554/live/tcp_test/control=video"
                .parse()
                .unwrap(),
        )
        .version(RtspVersion::V1)
        .header(RtspHeader::CSeq, "2")
        .header(RtspHeader::Transport, "RTP/AVP/TCP;unicast;interleaved=0-1")
        .build()
        .unwrap();
    let res = send_and_recv_response(&mut play_client, play_setup).await;
    assert_eq!(res.status(), RtspStatus::OK);
    let play_transport = res.headers().transport().expect("missing Transport header");
    assert!(play_transport.profile.unwrap().is_tcp());
    assert_eq!(play_transport.interleaved, Some((0, 1)));
    assert!(play_transport.server_port.is_none());

    let play_session_id = res
        .headers()
        .get_unique(RtspHeader::Session)
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();

    let play = RtspRequest::builder()
        .method(RtspMethod::Play)
        .uri("rtsp://127.0.0.1:8554/live/tcp_test".parse().unwrap())
        .version(RtspVersion::V1)
        .header(RtspHeader::CSeq, "3")
        .header(RtspHeader::Session, &play_session_id)
        .build()
        .unwrap();
    let res = send_and_recv_response(&mut play_client, play).await;
    assert_eq!(res.status(), RtspStatus::OK);

    for seq in 56u16..=58 {
        let rtp_bytes = RtpTrivialPacket {
            header: RtpHeader {
                version: 2,
                padding: false,
                extension: false,
                csrc_count: 0,
                marker: true,
                payload_type: 96,
                sequence_number: seq,
                timestamp: 90000 + (seq as u32) * 9000,
                ssrc: 0x11223344,
                csrc_list: vec![],
                header_extension: None,
            },
            payload: Bytes::from(idr_nalu.clone()),
        }
        .encode_to_bytes()
        .unwrap();
        pub_client
            .send(RtspMessage::Interleaved(RtspInterleavedPacket {
                channel_id: 0,
                payload: rtp_bytes,
            }))
            .await
            .unwrap();
    }

    let interleaved = loop {
        match tokio::time::timeout(Duration::from_secs(3), play_client.next())
            .await
            .expect("timed out waiting for interleaved RTP packet")
            .expect("play stream closed")
            .expect("play decode error")
        {
            RtspMessage::Interleaved(pkt) if pkt.channel_id == 0 => break pkt,
            RtspMessage::Interleaved(_) => continue,
            other => panic!("unexpected message on play client: {:?}", other),
        }
    };

    let rtp_pkt = RtpTrivialPacket::decode_from_bytes(interleaved.payload)
        .expect("interleaved payload should be a valid RTP packet");
    assert_eq!(rtp_pkt.header.version, 2);
    assert_eq!(rtp_pkt.header.payload_type, 96);

    let teardown = RtspRequest::builder()
        .method(RtspMethod::TearDown)
        .uri("rtsp://127.0.0.1:8554/live/tcp_test".parse().unwrap())
        .version(RtspVersion::V1)
        .header(RtspHeader::CSeq, "4")
        .header(RtspHeader::Session, &play_session_id)
        .build()
        .unwrap();
    let res = send_and_recv_response(&mut play_client, teardown).await;
    assert_eq!(res.status(), RtspStatus::OK);
}

#[tokio::test]
async fn rtsp_observability_introspection_and_topology() {
    use tracing_subscriber::layer::SubscriberExt;

    // The tracing dispatcher and the session tasks share the current thread.
    let (obs_hub, layer) = observability::ObservabilityHub::with_defaults();
    let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer));
    let mut center = StreamCenter::with_observability(obs_hub.clone());
    let stream_center_tx = center.handle();
    tokio::spawn(async move {
        let _ = center.run().await;
    });

    let spawn_obs_session = |obs_id: &str| {
        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let session_obs = RtspSessionObs::register_with_id(
            &obs_hub,
            obs_id.to_owned(),
            "127.0.0.1:50001".parse().unwrap(),
        );
        let mut session = RtspSession::new(
            stream_center_tx.clone(),
            server_io,
            "127.0.0.1:50001".parse().unwrap(),
        )
        .with_observability(session_obs)
        .with_middleware(Box::new(ResponseHeaderAppender));

        tokio::spawn(async move {
            let _ = session.run().await;
            session.finish_observability("closed");
        });
        Framed::new(client_io, RtspMessageFramed)
    };

    let mut pub_client = spawn_obs_session("rtsp-pub-1");
    let announce = RtspRequest::builder()
        .method(RtspMethod::Announce)
        .uri("rtsp://127.0.0.1:8554/live/obs_rtsp".parse().unwrap())
        .version(RtspVersion::V1)
        .header(RtspHeader::CSeq, "1")
        .header(RtspHeader::ContentType, MIME_APPLICATION_SDP)
        .header(RtspHeader::Authorization, "Bearer PRIVATE_AUTH_MARKER")
        .body(TEST_SDP.replace("streamid=0", "streamid=0?key=PRIVATE_SDP_MARKER"))
        .build()
        .unwrap();
    assert_eq!(
        send_and_recv_response(&mut pub_client, announce)
            .await
            .status(),
        RtspStatus::OK
    );

    let pub_setup = RtspRequest::builder()
        .method(RtspMethod::Setup)
        .uri(
            "rtsp://127.0.0.1:8554/live/obs_rtsp/streamid=0?key=PRIVATE_SDP_MARKER"
                .parse()
                .unwrap(),
        )
        .version(RtspVersion::V1)
        .header(RtspHeader::CSeq, "2")
        .header(RtspHeader::Transport, "RTP/AVP/TCP;unicast;mode=record")
        .build()
        .unwrap();
    let res = send_and_recv_response(&mut pub_client, pub_setup).await;
    assert_eq!(res.status(), RtspStatus::OK);
    let pub_sid = res
        .headers()
        .get_unique(RtspHeader::Session)
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();

    let record = RtspRequest::builder()
        .method(RtspMethod::Record)
        .uri("rtsp://127.0.0.1:8554/live/obs_rtsp".parse().unwrap())
        .version(RtspVersion::V1)
        .header(RtspHeader::CSeq, "3")
        .header(RtspHeader::Session, &pub_sid)
        .build()
        .unwrap();
    assert_eq!(
        send_and_recv_response(&mut pub_client, record)
            .await
            .status(),
        RtspStatus::OK
    );

    let pub_report = obs_hub
        .get_node(Some("rtsp_session"), "rtsp-pub-1", false)
        .expect("publisher rtsp_session node registered");
    let events = obs_hub.query_events(&observability::EventQuery {
        domain: Some("rtsp".to_owned()),
        ..Default::default()
    });
    assert!(events.iter().any(|ev| ev.kind == "rtsp.method"));
    let diagnostics = format!("{:?} {events:?}", pub_report.snapshot);
    assert!(!diagnostics.contains("PRIVATE_AUTH_MARKER"));
    assert!(!diagnostics.contains("PRIVATE_SDP_MARKER"));
    assert_eq!(pub_report.snapshot["state"], "recording");
    assert_eq!(pub_report.snapshot["stream_id"], "live/obs_rtsp");
    assert_eq!(pub_report.snapshot["methods"]["announce"], 1);
    assert_eq!(pub_report.snapshot["methods"]["setup"], 1);
    assert_eq!(pub_report.snapshot["methods"]["record"], 1);
    assert_eq!(
        pub_report.snapshot["tracks"][0]["transport"]["transport"],
        "tcp_interleaved"
    );

    let stream_report = obs_hub
        .get_node(Some("stream"), "live/obs_rtsp", false)
        .expect("stream node registered");
    assert_eq!(
        stream_report.snapshot["topology"]["publisher"]["protocol"],
        "rtsp"
    );
    assert_eq!(
        stream_report.snapshot["topology"]["publisher"]["session_id"],
        "rtsp-pub-1"
    );
}

const RECORD_TRANSPORT: &str = "RTP/AVP/TCP;unicast;mode=record";
const PLAY_TRANSPORT: &str = "RTP/AVP/TCP;unicast;interleaved=0-1";

fn control(method: RtspMethod, path: &str) -> rtsp_formats::request::builder::RtspRequestBuilder {
    RtspRequest::builder()
        .method(method)
        .version(RtspVersion::V1)
        .uri(
            format!("rtsp://127.0.0.1:8554/live/{path}")
                .parse()
                .unwrap(),
        )
        .header(RtspHeader::CSeq, "1")
}

fn session_id(response: &RtspResponse) -> String {
    response
        .headers()
        .get_unique(RtspHeader::Session)
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned()
}

fn test_id() -> StreamIdentifier {
    StreamIdentifier::new("live".into(), "source".into()).unwrap()
}

#[tokio::test]
async fn announce_scopes_recording_and_failed_setup_does_not_commit_a_track() {
    let center = spawn_stream_center();
    let mut client = spawn_rtsp_session(center.clone());
    let record = control(RtspMethod::Record, "source").build().unwrap();
    assert_eq!(
        send_and_recv_response(&mut client, record).await.status(),
        RtspStatus::MethodNotValidInThisState
    );
    let sdp = format!(
        "{TEST_SDP}m=audio 0 RTP/AVP 97\r\na=rtpmap:97 unsupported/48000\r\na=control:streamid=1\r\n"
    );
    let announce = control(RtspMethod::Announce, "source")
        .header(RtspHeader::ContentType, MIME_APPLICATION_SDP)
        .body(sdp)
        .build()
        .unwrap();
    assert_eq!(
        send_and_recv_response(&mut client, announce.clone())
            .await
            .status(),
        RtspStatus::OK
    );

    let setup = |path, transport: &str| {
        control(RtspMethod::Setup, path).header(RtspHeader::Transport, transport)
    };
    for (path, transport, status) in [
        ("other/streamid=0", RECORD_TRANSPORT, RtspStatus::NotFound),
        ("source/streamid=00", RECORD_TRANSPORT, RtspStatus::NotFound),
        (
            "source/streamid=0?token=PRIVATE_SETUP",
            RECORD_TRANSPORT,
            RtspStatus::NotFound,
        ),
        (
            "source/streamid=0",
            PLAY_TRANSPORT,
            RtspStatus::MethodNotValidInThisState,
        ),
        (
            "source/streamid=1",
            RECORD_TRANSPORT,
            RtspStatus::UnsupportedMediaType,
        ),
    ] {
        let response =
            send_and_recv_response(&mut client, setup(path, transport).build().unwrap()).await;
        assert_eq!(response.status(), status);
        assert!(response.headers().get_unique(RtspHeader::Session).is_none());
        assert!(matches!(
            center.describe(&test_id()).await,
            Err(StreamCenterError::StreamNotFound(_))
        ));
    }

    // A duplicate publication fails *after* track construction. Retry must still use channels 0/1.
    let other = center
        .publish(PublishRequest::new(PublishProtocol::RTMP, test_id()))
        .await
        .unwrap();
    let first = setup("source/streamid=0", RECORD_TRANSPORT)
        .build()
        .unwrap();
    let duplicate = send_and_recv_response(&mut client, first.clone()).await;
    assert_eq!(duplicate.status(), RtspStatus::BadRequest);
    assert!(
        duplicate
            .headers()
            .get_unique(RtspHeader::Session)
            .is_none()
    );
    other.close().await.unwrap();

    let response = send_and_recv_response(&mut client, first).await;
    assert_eq!(response.status(), RtspStatus::OK);
    assert_eq!(
        response.headers().transport().unwrap().interleaved,
        Some((0, 1))
    );
    let sid = session_id(&response);
    let key = center.describe(&test_id()).await.unwrap().key();
    let second = setup("source/streamid=1", RECORD_TRANSPORT)
        .header(RtspHeader::Session, &sid)
        .build()
        .unwrap();
    assert_eq!(
        send_and_recv_response(&mut client, second).await.status(),
        RtspStatus::UnsupportedMediaType
    );
    assert_eq!(center.describe(&test_id()).await.unwrap().key(), key);
    let announce_again = control(RtspMethod::Announce, "source")
        .header(RtspHeader::Session, &sid)
        .header(RtspHeader::ContentType, MIME_APPLICATION_SDP)
        .body(TEST_SDP.to_owned())
        .build()
        .unwrap();
    assert_eq!(
        send_and_recv_response(&mut client, announce_again)
            .await
            .status(),
        RtspStatus::MethodNotValidInThisState
    );
    let record = |path| {
        control(RtspMethod::Record, path)
            .header(RtspHeader::Session, &sid)
            .build()
            .unwrap()
    };
    assert_eq!(
        send_and_recv_response(&mut client, record("other"))
            .await
            .status(),
        RtspStatus::SessionNotFound
    );
    assert_eq!(
        send_and_recv_response(&mut client, record("source"))
            .await
            .status(),
        RtspStatus::OK
    );
    let teardown = control(RtspMethod::TearDown, "source")
        .header(RtspHeader::Session, &sid)
        .build()
        .unwrap();
    assert_eq!(
        send_and_recv_response(&mut client, teardown).await.status(),
        RtspStatus::OK
    );
    assert!(matches!(
        center.describe(&test_id()).await,
        Err(StreamCenterError::StreamNotFound(_))
    ));
}

async fn video_source(center: &StreamCenterHandle) -> Publication {
    use codec_common::video::{VideoConfig, Vp8VideoConfig};
    let publication = center
        .publish(PublishRequest::new(PublishProtocol::RTMP, test_id()))
        .await
        .unwrap();
    publication
        .send(MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::Vp8(Vp8VideoConfig::default())),
            layer_id: None,
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while center
            .describe(&test_id())
            .await
            .unwrap()
            .video_config
            .is_none()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("source config visible to DESCRIBE");
    publication
}

async fn setup_player(
    client: &mut Framed<DuplexStream, RtspMessageFramed>,
    transport: &str,
) -> RtspResponse {
    let describe = control(RtspMethod::Describe, "source").build().unwrap();
    assert_eq!(
        send_and_recv_response(client, describe).await.status(),
        RtspStatus::OK
    );
    let setup = control(RtspMethod::Setup, "source/control=video")
        .header(RtspHeader::Transport, transport)
        .build()
        .unwrap();
    let reply = send_and_recv_response(client, setup).await;
    assert_eq!(reply.status(), RtspStatus::OK);
    reply
}

fn play(sid: &str) -> RtspRequest {
    control(RtspMethod::Play, "source")
        .header(RtspHeader::Session, sid)
        .build()
        .unwrap()
}

#[derive(Debug)]
struct PlayAuth {
    describe_expiry: Option<std::time::SystemTime>,
}

impl server_utils::auth::AuthMiddleware for PlayAuth {
    fn authenticate<'a>(
        &'a self,
        req: &'a server_utils::auth::AuthRequest<'_>,
    ) -> server_utils::auth::AuthFuture<'a> {
        use server_utils::auth::{AuthCredential, AuthError, Grant};
        Box::pin(async move {
            let line = req.rtsp.expect("RTSP request line");
            let subject = match req.credential {
                AuthCredential::RawAuthorization(value) => {
                    assert_eq!(line.method, "DESCRIBE");
                    if !value.contains(&format!("uri=\"{}\"", line.target)) {
                        return Err(AuthError::forbidden("Digest target mismatch"));
                    }
                    "alice"
                }
                AuthCredential::Bearer(subject) => subject,
                _ => "alice",
            };
            if line.method == "PLAY"
                && let Some(expiry) = self.describe_expiry
            {
                tokio::time::sleep(
                    expiry
                        .duration_since(std::time::SystemTime::now())
                        .unwrap_or_default(),
                )
                .await;
            }
            Ok(Grant {
                subject: Some(subject.to_owned()),
                expires_at: self.describe_expiry.filter(|_| line.method == "DESCRIBE"),
                ..Default::default()
            })
        })
    }
}

#[tokio::test]
async fn digest_uses_exact_request_line_and_play_cannot_switch_subjects() {
    let center = spawn_stream_center();
    let _source = video_source(&center).await;
    let mut client = spawn_authenticated_session(
        center.clone(),
        std::sync::Arc::new(PlayAuth {
            describe_expiry: None,
        }),
    );
    let target = "RTSP://127.0.0.1:8554/live/./source";
    for (claimed, expected) in [
        ("rtsp://127.0.0.1:8554/live/source", RtspStatus::Forbidden),
        (target, RtspStatus::OK),
    ] {
        let request = RtspRequest::parse(&format!(
            "DESCRIBE {target} RTSP/1.0\r\nCSeq: 1\r\nAuthorization: Digest username=\"alice\", realm=\"live\", nonce=\"n\", uri=\"{claimed}\", response=\"abc\"\r\n\r\n"
        )).unwrap();
        assert_eq!(
            send_and_recv_response(&mut client, request).await.status(),
            expected
        );
    }
    let setup = control(RtspMethod::Setup, "source/control=video")
        .header(RtspHeader::Transport, PLAY_TRANSPORT)
        .build()
        .unwrap();
    let sid = session_id(&send_and_recv_response(&mut client, setup).await);
    let switch = control(RtspMethod::Play, "source")
        .header(RtspHeader::Session, &sid)
        .header(RtspHeader::Authorization, "Bearer bob")
        .build()
        .unwrap();
    assert_eq!(
        send_and_recv_response(&mut client, switch).await.status(),
        RtspStatus::Forbidden
    );
    assert!(
        center
            .describe(&test_id())
            .await
            .unwrap()
            .subscribers
            .is_empty()
    );
    assert_eq!(
        send_and_recv_response(&mut client, play(&sid))
            .await
            .status(),
        RtspStatus::OK
    );
}

#[tokio::test]
async fn expired_describe_grant_is_forbidden_during_and_before_play_authentication() {
    let center = spawn_stream_center();
    let _source = video_source(&center).await;
    let mut client = spawn_authenticated_session(
        center.clone(),
        std::sync::Arc::new(PlayAuth {
            describe_expiry: Some(std::time::SystemTime::now() + Duration::from_millis(250)),
        }),
    );
    let sid = session_id(&setup_player(&mut client, PLAY_TRANSPORT).await);
    for _ in 0..2 {
        assert_eq!(
            send_and_recv_response(&mut client, play(&sid))
                .await
                .status(),
            RtspStatus::Forbidden
        );
    }
    assert!(
        center
            .describe(&test_id())
            .await
            .unwrap()
            .subscribers
            .is_empty()
    );
}

#[tokio::test]
async fn stale_play_releases_udp_and_session_before_redescribe_on_same_connection() {
    let center = spawn_stream_center();
    let first = video_source(&center).await;
    let mut client = spawn_rtsp_session(center.clone());
    let setup = setup_player(&mut client, "RTP/AVP;unicast;client_port=52000-52001").await;
    let first_sid = session_id(&setup);
    let ports = setup.headers().transport().unwrap().server_port.unwrap();
    let replace = control(RtspMethod::Describe, "source").build().unwrap();
    assert_eq!(
        send_and_recv_response(&mut client, replace).await.status(),
        RtspStatus::MethodNotValidInThisState
    );
    first.close().await.unwrap();
    let replacement = video_source(&center).await;
    assert_eq!(
        send_and_recv_response(&mut client, play(&first_sid))
            .await
            .status(),
        RtspStatus::MethodNotValidInThisState
    );
    assert!(
        center
            .describe(&test_id())
            .await
            .unwrap()
            .subscribers
            .is_empty()
    );
    for port in [ports.0, ports.1] {
        tokio::net::UdpSocket::bind(("0.0.0.0", port))
            .await
            .expect("obsolete UDP sockets released");
    }
    assert_eq!(
        send_and_recv_response(&mut client, play(&first_sid))
            .await
            .status(),
        RtspStatus::SessionNotFound
    );

    let new_sid = session_id(&setup_player(&mut client, PLAY_TRANSPORT).await);
    assert_ne!(new_sid, first_sid);
    assert_eq!(
        send_and_recv_response(&mut client, play(&new_sid))
            .await
            .status(),
        RtspStatus::OK
    );
    assert_eq!(
        center.describe(&test_id()).await.unwrap().subscribers.len(),
        1
    );
    replacement.close().await.unwrap();
}

#[tokio::test]
async fn busy_play_keeps_setup_for_the_same_play_request() {
    let center = spawn_stream_center();
    let publication = video_source(&center).await;
    let (handle, mut events) = test_support::channel();
    let upstream = center.clone();
    let proxy = tokio::spawn(async move {
        let mut busy = true;
        while let Some(event) = events.recv().await {
            if busy && let StreamCenterEvent::Subscribe { result_sender, .. } = event {
                busy = false;
                result_sender.send(Err(StreamCenterError::Busy)).unwrap();
            } else {
                test_support::forward(&upstream, event).unwrap();
            }
        }
    });
    let mut client = spawn_rtsp_session(handle);
    let sid = session_id(&setup_player(&mut client, PLAY_TRANSPORT).await);
    assert_eq!(
        send_and_recv_response(&mut client, play(&sid))
            .await
            .status(),
        RtspStatus::ServiceUnavailable
    );
    assert_eq!(
        send_and_recv_response(&mut client, play(&sid))
            .await
            .status(),
        RtspStatus::OK
    );
    drop(client);
    tokio::time::timeout(Duration::from_secs(3), proxy)
        .await
        .expect("client disconnect closes the session")
        .unwrap();
    assert!(
        center
            .describe(&test_id())
            .await
            .unwrap()
            .subscribers
            .is_empty()
    );
    publication.close().await.unwrap();
}

#[tokio::test]
async fn missing_source_at_play_invalidates_setup() {
    let center = spawn_stream_center();
    let publication = video_source(&center).await;
    let mut client = spawn_rtsp_session(center);
    let sid = session_id(&setup_player(&mut client, PLAY_TRANSPORT).await);
    publication.close().await.unwrap();
    assert_eq!(
        send_and_recv_response(&mut client, play(&sid))
            .await
            .status(),
        RtspStatus::NotFound
    );
    assert_eq!(
        send_and_recv_response(&mut client, play(&sid))
            .await
            .status(),
        RtspStatus::SessionNotFound
    );
}
