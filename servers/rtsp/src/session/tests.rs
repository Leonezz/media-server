use std::time::Duration;

use futures::{SinkExt, StreamExt};
use iana_formats::media_types::MIME_APPLICATION_SDP;
use rtp_formats::{header::RtpHeaderBuilder, packet::RtpTrivialPacket};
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
use tokio::io::{AsyncWriteExt, DuplexStream};
use tokio_util::{bytes::Bytes, codec::Framed};
use wire_codec::{WireDecode, WireEncode};

use super::*;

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
    spawn_authenticated_session(
        stream_center_tx,
        server_utils::auth::AdmissionService::local_development(),
    )
}

fn spawn_authenticated_session(
    stream_center_tx: StreamCenterHandle,
    auth: server_utils::auth::AdmissionService,
) -> Framed<DuplexStream, RtspMessageFramed> {
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let mut session = RtspSession::new(
        stream_center_tx,
        server_io,
        "127.0.0.1:50000".parse().unwrap(),
        auth,
    );

    tokio::spawn(async move {
        let _ = session.run().await;
    });

    Framed::new(client_io, RtspMessageFramed::default())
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

    let announce = RtspRequest::builder(
        RtspMethod::Announce,
        "rtsp://127.0.0.1:8554/live/tcp_test"
            .parse::<url::Url>()
            .unwrap(),
    )
    .version(RtspVersion::V1)
    .header(RtspHeader::CSeq, "1")
    .unwrap()
    .body(rtsp_formats::header::ContentType::Sdp, TEST_SDP.to_owned())
    .build()
    .unwrap();
    let res = send_and_recv_response(&mut pub_client, announce).await;
    assert_eq!(res.status(), RtspStatus::OK);

    let pub_setup = RtspRequest::builder(
        RtspMethod::Setup,
        "rtsp://127.0.0.1:8554/live/tcp_test/streamid=0"
            .parse::<url::Url>()
            .unwrap(),
    )
    .version(RtspVersion::V1)
    .header(RtspHeader::CSeq, "2")
    .unwrap()
    .header(RtspHeader::Transport, "RTP/AVP/TCP;unicast;mode=record")
    .unwrap()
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

    let record = RtspRequest::builder(
        RtspMethod::Record,
        "rtsp://127.0.0.1:8554/live/tcp_test"
            .parse::<url::Url>()
            .unwrap(),
    )
    .version(RtspVersion::V1)
    .header(RtspHeader::CSeq, "3")
    .unwrap()
    .header(RtspHeader::Session, &pub_session_id)
    .unwrap()
    .build()
    .unwrap();
    let res = send_and_recv_response(&mut pub_client, record).await;
    assert_eq!(res.status(), RtspStatus::OK);

    let idr_nalu = vec![0x65, 0x88, 0x84, 0x00, 0x33, 0xff];
    for seq in 1u16..=55 {
        let pkt = RtpTrivialPacket::new(
            RtpHeaderBuilder::new(96u8.try_into().unwrap())
                .marker(true)
                .sequence_number(seq)
                .timestamp(90000 + u32::from(seq) * 9000)
                .ssrc(0x11223344)
                .build(),
            Bytes::from(if seq == 1 {
                TEST_SPS.to_vec()
            } else if seq == 2 {
                TEST_PPS.to_vec()
            } else {
                idr_nalu.clone()
            }),
        );
        let rtp_bytes = pkt.encode_to_bytes().unwrap();
        pub_client
            .send(RtspMessage::Interleaved(
                RtspInterleavedPacket::try_new(0, rtp_bytes).unwrap(),
            ))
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

    let describe = RtspRequest::builder(
        RtspMethod::Describe,
        "rtsp://127.0.0.1:8554/live/tcp_test"
            .parse::<url::Url>()
            .unwrap(),
    )
    .version(RtspVersion::V1)
    .header(RtspHeader::CSeq, "1")
    .unwrap()
    .header(RtspHeader::Accept, MIME_APPLICATION_SDP)
    .unwrap()
    .build()
    .unwrap();
    let res = send_and_recv_response(&mut play_client, describe).await;
    assert_eq!(res.status(), RtspStatus::OK);
    assert!(res.body_text().unwrap().unwrap().contains("control=video"));

    let play_setup = RtspRequest::builder(
        RtspMethod::Setup,
        "rtsp://127.0.0.1:8554/live/tcp_test/control=video"
            .parse::<url::Url>()
            .unwrap(),
    )
    .version(RtspVersion::V1)
    .header(RtspHeader::CSeq, "2")
    .unwrap()
    .header(RtspHeader::Transport, "RTP/AVP/TCP;unicast;interleaved=0-1")
    .unwrap()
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

    let play = RtspRequest::builder(
        RtspMethod::Play,
        "rtsp://127.0.0.1:8554/live/tcp_test"
            .parse::<url::Url>()
            .unwrap(),
    )
    .version(RtspVersion::V1)
    .header(RtspHeader::CSeq, "3")
    .unwrap()
    .header(RtspHeader::Session, &play_session_id)
    .unwrap()
    .build()
    .unwrap();
    let res = send_and_recv_response(&mut play_client, play).await;
    assert_eq!(res.status(), RtspStatus::OK);

    for seq in 56u16..=58 {
        let rtp_bytes = RtpTrivialPacket::new(
            RtpHeaderBuilder::new(96u8.try_into().unwrap())
                .marker(true)
                .sequence_number(seq)
                .timestamp(90000 + u32::from(seq) * 9000)
                .ssrc(0x11223344)
                .build(),
            Bytes::from(idr_nalu.clone()),
        )
        .encode_to_bytes()
        .unwrap();
        pub_client
            .send(RtspMessage::Interleaved(
                RtspInterleavedPacket::try_new(0, rtp_bytes).unwrap(),
            ))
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

    let rtp_pkt = RtpTrivialPacket::decode_exact(interleaved.into_payload())
        .expect("interleaved payload should be a valid RTP packet");
    assert_eq!(rtp_pkt.header.payload_type(), 96);

    let teardown = RtspRequest::builder(
        RtspMethod::TearDown,
        "rtsp://127.0.0.1:8554/live/tcp_test"
            .parse::<url::Url>()
            .unwrap(),
    )
    .version(RtspVersion::V1)
    .header(RtspHeader::CSeq, "4")
    .unwrap()
    .header(RtspHeader::Session, &play_session_id)
    .unwrap()
    .build()
    .unwrap();
    let res = send_and_recv_response(&mut play_client, teardown).await;
    assert_eq!(res.status(), RtspStatus::OK);
}

#[tokio::test]
async fn rtsp_observability_introspection_and_topology() {
    use server_utils::auth::{
        AuthCredential, AuthError, AuthFuture, AuthRequest, Authenticator, Identity,
    };
    #[derive(Debug)]
    struct TestIdentity;
    impl Authenticator for TestIdentity {
        fn authenticate<'a>(&'a self, r: &'a AuthRequest<'_>) -> AuthFuture<'a> {
            Box::pin(async move {
                match r.credential {
                    AuthCredential::None => Ok(Identity::authenticated("fixture", "viewer")),
                    AuthCredential::Bearer(t) if t == "PRIVATE_AUTH_MARKER" => {
                        Ok(Identity::authenticated("fixture", "publisher"))
                    }
                    _ => Err(AuthError::unauthorized("unknown credential")),
                }
            })
        }
    }
    let obs_hub = observability::ObservabilityHub::with_defaults();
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
            server_utils::auth::AdmissionService::new(
                std::sync::Arc::new(TestIdentity),
                std::sync::Arc::new(server_utils::auth::RequireIdentity),
            ),
        )
        .with_observability(session_obs);

        tokio::spawn(async move {
            let _ = session.run().await;
            session.finish_observability("closed");
        });
        Framed::new(client_io, RtspMessageFramed::default())
    };

    let mut pub_client = spawn_obs_session("rtsp-pub-1");
    let announce = RtspRequest::builder(
        RtspMethod::Announce,
        "rtsp://127.0.0.1:8554/live/obs_rtsp"
            .parse::<url::Url>()
            .unwrap(),
    )
    .version(RtspVersion::V1)
    .header(RtspHeader::CSeq, "1")
    .unwrap()
    .header(RtspHeader::Authorization, "Bearer PRIVATE_AUTH_MARKER")
    .unwrap()
    .body(
        rtsp_formats::header::ContentType::Sdp,
        TEST_SDP.replace("streamid=0", "streamid=0?key=PRIVATE_SDP_MARKER"),
    )
    .build()
    .unwrap();
    assert_eq!(
        send_and_recv_response(&mut pub_client, announce)
            .await
            .status(),
        RtspStatus::OK
    );

    let pub_setup = RtspRequest::builder(
        RtspMethod::Setup,
        "rtsp://127.0.0.1:8554/live/obs_rtsp/streamid=0?key=PRIVATE_SDP_MARKER"
            .parse::<url::Url>()
            .unwrap(),
    )
    .version(RtspVersion::V1)
    .header(RtspHeader::CSeq, "2")
    .unwrap()
    .header(RtspHeader::Transport, "RTP/AVP/TCP;unicast;mode=record")
    .unwrap()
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

    let record = RtspRequest::builder(
        RtspMethod::Record,
        "rtsp://127.0.0.1:8554/live/obs_rtsp"
            .parse::<url::Url>()
            .unwrap(),
    )
    .version(RtspVersion::V1)
    .header(RtspHeader::CSeq, "3")
    .unwrap()
    .header(RtspHeader::Session, &pub_sid)
    .unwrap()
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
    let events = obs_hub
        .read_events(&observability::EventQuery {
            domain: Some("rtsp".to_owned()),
            ..Default::default()
        })
        .events;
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
    RtspRequest::builder(
        method,
        format!("rtsp://127.0.0.1:8554/live/{path}")
            .parse::<url::Url>()
            .unwrap(),
    )
    .version(RtspVersion::V1)
    .header(RtspHeader::CSeq, "1")
    .unwrap()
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

const RECORD_BYE: &[u8] = &[
    0x80, 201, 0, 1, 0, 0, 0, 7, 0x81, 202, 0, 2, 0, 0, 0, 7, 1, 1, b'x', 0, 0x81, 203, 0, 1, 0, 0,
    0, 7,
];

#[derive(Clone, Copy, Debug)]
enum RecordingEnd {
    Teardown,
    TcpEof,
    Bye,
}

async fn record_to_close(sdp: &str, packets: &[Bytes], end: RecordingEnd) -> Vec<MediaFrame> {
    use stream_center::{events::SubscribeRequest, stream_source::PlayProtocol};

    let center = spawn_stream_center();
    let mut client = spawn_rtsp_session(center.clone());
    let announce = control(RtspMethod::Announce, "source")
        .body(rtsp_formats::header::ContentType::Sdp, sdp.to_owned())
        .build()
        .unwrap();
    assert_eq!(
        send_and_recv_response(&mut client, announce).await.status(),
        RtspStatus::OK
    );
    let setup = control(RtspMethod::Setup, "source/streamid=0")
        .header(RtspHeader::Transport, RECORD_TRANSPORT)
        .unwrap()
        .build()
        .unwrap();
    let response = send_and_recv_response(&mut client, setup).await;
    assert_eq!(response.status(), RtspStatus::OK);
    let sid = session_id(&response);
    let request = |method| {
        control(method, "source")
            .header(RtspHeader::Session, &sid)
            .unwrap()
            .build()
            .unwrap()
    };
    assert_eq!(
        send_and_recv_response(&mut client, request(RtspMethod::Record))
            .await
            .status(),
        RtspStatus::OK
    );
    let mut sub = center
        .subscribe(SubscribeRequest::current(
            PlayProtocol::RTSP,
            test_id(),
            Default::default(),
        ))
        .await
        .unwrap();
    for bytes in packets {
        let packet = RtspInterleavedPacket::try_new(0, bytes.clone()).unwrap();
        client.send(RtspMessage::Interleaved(packet)).await.unwrap();
    }
    let mut frames = Vec::new();
    match end {
        RecordingEnd::Teardown => assert_eq!(
            send_and_recv_response(&mut client, request(RtspMethod::TearDown))
                .await
                .status(),
            RtspStatus::OK
        ),
        RecordingEnd::TcpEof => drop(client),
        RecordingEnd::Bye => {
            // RR, SDES with a CNAME, then BYE. Observe a decoded-order AU
            // while the sender still has its RTSP control connection open.
            let bye = Bytes::from_static(RECORD_BYE);
            let packet = RtspInterleavedPacket::try_new(1, bye).unwrap();
            client.send(RtspMessage::Interleaved(packet)).await.unwrap();
            while !matches!(frames.last(), Some(MediaFrame::Video { .. })) {
                frames.push(
                    tokio::time::timeout(Duration::from_secs(2), sub.recv())
                        .await
                        .unwrap()
                        .unwrap()
                        .expect("video before TCP EOF"),
                );
            }
            drop(client);
        }
    }
    while let Some(frame) = tokio::time::timeout(Duration::from_secs(2), sub.recv())
        .await
        .unwrap()
        .unwrap()
    {
        frames.push(frame);
    }
    frames
}

#[tokio::test]
async fn recording_drains_interleaved_aac_before_teardown_or_clean_tcp_eof() {
    let sdp = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=live/source\r\nt=0 0\r\n\
            m=audio 0 RTP/AVP 98\r\na=rtpmap:98 MPEG4-GENERIC/48000/2\r\n\
            a=fmtp:98 streamtype=5;profile-level-id=1;mode=AAC-hbr;config=1194;sizeLength=13;indexLength=3;indexDeltaLength=3;constantDuration=960;maxDisplacement=6720;de-interleaveBufferSize=4\r\n\
            a=control:streamid=0\r\n";
    let packets = [Bytes::from_static(&[
        0x80, 0xe2, 0, 100, 0, 0, 0, 0, 0, 0, 0, 1, 0, 80, 0, 8, 0, 9, 0, 9, 0, 9, 0, 9, 0, 2, 4,
        6, 8,
    ])];
    for end in [RecordingEnd::Teardown, RecordingEnd::TcpEof] {
        let mut ids = Vec::new();
        for frame in record_to_close(sdp, &packets, end).await {
            if let MediaFrame::Audio { payload, .. } = frame {
                ids.push(payload[0]);
            }
        }
        assert_eq!(ids, [0, 2, 4, 6, 8]);
    }
}

// Drive the session directly so closure can win the select even when data
// is in the kernel's receive queue but Tokio has not seen a readiness edge.
async fn record_queued_udp(sdp: &str, packets: &[Bytes], end: RecordingEnd) -> Vec<MediaFrame> {
    use stream_center::{events::SubscribeRequest, stream_source::PlayProtocol};
    let center = spawn_stream_center();
    let (server, client) = tokio::io::duplex(64 * 1024);
    let mut session = RtspSession::new(
        center.clone(),
        server,
        "127.0.0.1:50000".parse().unwrap(),
        AdmissionService::local_development(),
    );
    let mut client = Framed::new(client, RtspMessageFramed::default());
    let rtp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let rtcp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let transport = format!(
        "RTP/AVP;unicast;mode=record;client_port={}-{}",
        rtp.local_addr().unwrap().port(),
        rtcp.local_addr().unwrap().port()
    );
    session
        .respond(
            control(RtspMethod::Announce, "source")
                .body(rtsp_formats::header::ContentType::Sdp, sdp.to_owned())
                .build()
                .unwrap(),
        )
        .await
        .unwrap();
    session
        .respond(
            control(RtspMethod::Setup, "source/streamid=0")
                .header(RtspHeader::Transport, transport)
                .unwrap()
                .build()
                .unwrap(),
        )
        .await
        .unwrap();
    session.flush_tcp().await.unwrap();
    let Some(Ok(RtspMessage::Response(announce))) = client.next().await else {
        panic!("ANNOUNCE")
    };
    assert_eq!(announce.status(), RtspStatus::OK);
    let Some(Ok(RtspMessage::Response(setup))) = client.next().await else {
        panic!("SETUP")
    };
    assert_eq!(setup.status(), RtspStatus::OK);
    let transport = setup.headers().transport().unwrap();
    let (port, _) = transport
        .unicast_ports(transport.server_port.unwrap(), setup.version())
        .unwrap();
    let sid = session_id(&setup);
    let request = |method| {
        control(method, "source")
            .header(RtspHeader::Session, &sid)
            .unwrap()
            .build()
            .unwrap()
    };
    session.respond(request(RtspMethod::Record)).await.unwrap();
    session.flush_tcp().await.unwrap();
    let Some(Ok(RtspMessage::Response(record))) = client.next().await else {
        panic!("RECORD")
    };
    assert_eq!(record.status(), RtspStatus::OK);
    let mut sub = center
        .subscribe(SubscribeRequest::current(
            PlayProtocol::RTSP,
            test_id(),
            Default::default(),
        ))
        .await
        .unwrap();
    // Establish SSRC 7. The last packet has the smaller DON and must be
    // processed before the source closes, even if RTCP won the select.
    session.receive_udp(0, false, &packets[0]).await.unwrap();
    for packet in &packets[1..] {
        assert_eq!(
            rtp.send_to(packet, ("127.0.0.1", port)).unwrap(),
            packet.len()
        );
    }
    match end {
        RecordingEnd::Teardown => session
            .respond(request(RtspMethod::TearDown))
            .await
            .unwrap(),
        RecordingEnd::TcpEof => {
            client.get_mut().shutdown().await.unwrap();
            session.run().await.unwrap();
        }
        RecordingEnd::Bye => {
            session.receive_udp(0, true, RECORD_BYE).await.unwrap();
            session.cleanup_stream_role().await.unwrap();
        }
    }
    let mut frames = Vec::new();
    while let Some(frame) = tokio::time::timeout(Duration::from_secs(2), sub.recv())
        .await
        .unwrap()
        .unwrap()
    {
        frames.push(frame);
    }
    frames
}

#[tokio::test]
async fn recording_drains_vvc_on_teardown_clean_tcp_eof_or_bye() {
    use codec_common::video::{VideoCodecCommon, VideoFrameUnit, reader::parse_to_nal_units};
    use rtp_formats::codec::vvc::{VvcRtpPacket, VvcRtpPayload};

    let sdp = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=live/source\r\nt=0 0\r\n\
         m=video 0 RTP/AVP 108\r\na=rtpmap:108 H266/90000\r\n\
         a=fmtp:108 sprop-max-don-diff=13;sprop-depack-buf-bytes=1024;depack-buf-cap=1\r\n\
         a=control:streamid=0\r\n";
    // The first packet reported by FFprobe is a seven-NAL VTM IDR.
    let sample = include_bytes!("../../../../analyzer/inputs/tests/vtm.vvc");
    let VideoFrameUnit::Vvc { unit: idr } =
        parse_to_nal_units(&sample[..364], VideoCodecCommon::VVC, None).unwrap()
    else {
        panic!("expected a VVC picture");
    };
    assert_eq!(idr.units().len(), 7);
    // Reverse two complete pictures. Neither can leave the DON window
    // before shutdown, even though both RTP marker bits have been seen.
    let packets = [(65535, 12000, 7), (0, 9000, 0)].map(|(seq, timestamp, donl)| {
        let h = RtpHeaderBuilder::new(108.try_into().unwrap())
            .ssrc(7)
            .sequence_number(seq)
            .timestamp(timestamp)
            .marker(true)
            .build();
        let payload = VvcRtpPacket {
            donl: Some(donl),
            payload: VvcRtpPayload::Aggregation(idr.as_ref().clone().into_nals()),
        }
        .encode_to_bytes()
        .unwrap();
        RtpTrivialPacket::new(h, payload).encode_to_bytes().unwrap()
    });
    for end in [
        RecordingEnd::Teardown,
        RecordingEnd::TcpEof,
        RecordingEnd::Bye,
    ] {
        for (transport, frames) in [
            ("TCP", record_to_close(sdp, &packets, end).await),
            ("UDP", record_queued_udp(sdp, &packets, end).await),
        ] {
            let mut pts = Vec::new();
            let mut configs = 0;
            for frame in frames {
                match &frame {
                    MediaFrame::VideoConfig { .. } => configs += 1,
                    MediaFrame::Video {
                        payload: VideoFrameUnit::Vvc { unit },
                        ..
                    } => {
                        assert_eq!(configs, 1);
                        assert_eq!(unit, &idr);
                        pts.push(frame.get_presentation_timestamp_ns());
                    }
                    _ => {}
                }
            }
            assert_eq!(pts, [0, 33_333_333], "{transport} {end:?}");
        }
    }
}

#[tokio::test]
async fn bad_announce_is_sampled_and_cannot_commit_a_presentation() {
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);
    let center = spawn_stream_center();
    let mut client = spawn_rtsp_session(center.clone());
    for i in 0..7 {
        let body = if i == 0 {
            Bytes::from_static(b"PRIVATE\xff")
        } else {
            Bytes::from_static(b"v=PRIVATE\r\n")
        };
        let request = control(RtspMethod::Announce, "source")
            .body(rtsp_formats::header::ContentType::Sdp, body)
            .build()
            .unwrap();
        let response = send_and_recv_response(&mut client, request).await;
        assert_eq!(response.status(), RtspStatus::BadRequest);
        assert!(response.body().is_none());
        assert!(response.headers().get_unique(RtspHeader::Session).is_none());
    }
    let output = logs.contents();
    assert_eq!(output.matches("rtsp.control").count(), 3, "{output}");
    assert!(output.contains("rtsp.body_utf8"), "{output}");
    assert!(output.contains("rtsp.parse_announce"), "{output}");
    assert!(output.contains("status=400"), "{output}");
    assert!(!output.contains("PRIVATE"));
    assert!(matches!(
        center.describe(&test_id()).await,
        Err(StreamCenterError::StreamNotFound(_))
    ));
    let valid = control(RtspMethod::Announce, "source")
        .body(rtsp_formats::header::ContentType::Sdp, TEST_SDP)
        .build()
        .unwrap();
    assert_eq!(
        send_and_recv_response(&mut client, valid).await.status(),
        RtspStatus::OK
    );
}

#[tokio::test]
async fn setup_reports_one_sampled_cause_without_committing_or_echoing_parameters() {
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);
    let center = spawn_stream_center();
    for (extra, expected, reason) in [
        (
            ";max-fs=PRIVATE_VALUE",
            RtspStatus::UnsupportedMediaType,
            "wire.invalid_integer",
        ),
        (
            "\r\na=rtpmap:96 PRIVATE_CODEC/90000",
            RtspStatus::BadRequest,
            "sdp.payload_conflict",
        ),
    ] {
        let mut client = spawn_rtsp_session(center.clone());
        let sdp = TEST_SDP.replace("aM48gA==", &format!("aM48gA=={extra}"));
        let announce = control(RtspMethod::Announce, "source")
            .body(rtsp_formats::header::ContentType::Sdp, sdp)
            .build()
            .unwrap();
        assert_eq!(
            send_and_recv_response(&mut client, announce).await.status(),
            RtspStatus::OK
        );
        let start = logs.contents().len();
        for _ in 0..7 {
            let setup = control(RtspMethod::Setup, "source/streamid=0")
                .header(RtspHeader::Transport, RECORD_TRANSPORT)
                .unwrap()
                .build()
                .unwrap();
            let response = send_and_recv_response(&mut client, setup).await;
            assert_eq!(response.status(), expected);
            assert!(response.body().is_none());
            assert!(response.headers().get_unique(RtspHeader::Session).is_none());
        }
        assert!(matches!(
            center.describe(&test_id()).await,
            Err(StreamCenterError::StreamNotFound(_))
        ));
        let output = logs.contents();
        let events = &output[start..];
        assert_eq!(events.matches("rtsp.control").count(), 3, "{events}");
        for fact in ["rtsp.setup_track", "media_index=0", "count=4", reason] {
            assert!(events.contains(fact), "{events}");
        }
        if expected == RtspStatus::UnsupportedMediaType {
            for fact in [
                "field=max_fs",
                "rtp.validate_payload",
                "pt=96",
                "status=415",
            ] {
                assert!(events.contains(fact), "{events}");
            }
        }
        assert!(!output.contains("PRIVATE_"));
        assert!(!output.contains("Z0IAKeNQ"));
    }
}

#[tokio::test]
async fn unsupported_h266_modes_and_av2_cannot_commit_a_record_track() {
    let center = spawn_stream_center();
    for description in [
        "H266/48000",
        "H266/90000/2",
        "H266/90000\r\na=fmtp:96 sprop-max-don-diff=1",
        "H266/90000\r\na=fmtp:96 sprop-max-don-diff=1;sprop-depack-buf-bytes=0",
        "H266/90000\r\na=fmtp:96 sprop-max-don-diff=32768;sprop-depack-buf-bytes=512",
        "H266/90000\r\na=fmtp:96 sprop-max-don-diff=1;sprop-depack-buf-bytes=4294967295",
        "H266/90000\r\na=fmtp:96 sprop-ols-id=1",
        "H266/90000\r\na=fmtp:96 level-id=67",
        "H266/90000\r\na=ssrc:7 fmtp:96 sprop-sps=PRIVATE_SET;sprop-pps=PRIVATE_PPS",
        "AV2/90000",
    ] {
        let mut client = spawn_rtsp_session(center.clone());
        let sdp = format!(
            "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=live\r\nt=0 0\r\n\
             m=video 0 RTP/AVP 96\r\na=rtpmap:96 {description}\r\na=control:streamid=0\r\n"
        );
        let announce = control(RtspMethod::Announce, "source")
            .body(rtsp_formats::header::ContentType::Sdp, sdp)
            .build()
            .unwrap();
        assert_eq!(
            send_and_recv_response(&mut client, announce).await.status(),
            RtspStatus::OK
        );
        let setup = control(RtspMethod::Setup, "source/streamid=0")
            .header(RtspHeader::Transport, RECORD_TRANSPORT)
            .unwrap()
            .build()
            .unwrap();
        let response = send_and_recv_response(&mut client, setup).await;
        assert_eq!(
            response.status(),
            RtspStatus::UnsupportedMediaType,
            "{description}"
        );
        assert!(response.headers().get_unique(RtspHeader::Session).is_none());
        assert!(matches!(
            center.describe(&test_id()).await,
            Err(StreamCenterError::StreamNotFound(_))
        ));
    }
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
        .body(rtsp_formats::header::ContentType::Sdp, sdp)
        .build()
        .unwrap();
    assert_eq!(
        send_and_recv_response(&mut client, announce.clone())
            .await
            .status(),
        RtspStatus::OK
    );

    let setup = |path, transport: &str| {
        control(RtspMethod::Setup, path)
            .header(RtspHeader::Transport, transport)
            .unwrap()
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
    assert_eq!(duplicate.status(), RtspStatus::ServiceUnavailable);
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
        .unwrap()
        .build()
        .unwrap();
    assert_eq!(
        send_and_recv_response(&mut client, second).await.status(),
        RtspStatus::UnsupportedMediaType
    );
    assert_eq!(center.describe(&test_id()).await.unwrap().key(), key);
    let announce_again = control(RtspMethod::Announce, "source")
        .header(RtspHeader::Session, &sid)
        .unwrap()
        .body(rtsp_formats::header::ContentType::Sdp, TEST_SDP.to_owned())
        .build()
        .unwrap();
    assert_eq!(
        send_and_recv_response(&mut client, announce_again)
            .await
            .status(),
        RtspStatus::MethodNotValidInThisState
    );
    let malformed = control(RtspMethod::Record, "source")
        .header(RtspHeader::Session, &sid)
        .unwrap()
        .header(RtspHeader::Authorization, "Bearer")
        .unwrap()
        .build()
        .unwrap();
    assert_eq!(
        send_and_recv_response(&mut client, malformed)
            .await
            .status(),
        RtspStatus::BadRequest
    );
    let record = |path| {
        control(RtspMethod::Record, path)
            .header(RtspHeader::Session, &sid)
            .unwrap()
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
        .unwrap()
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
        .unwrap()
        .build()
        .unwrap();
    let reply = send_and_recv_response(client, setup).await;
    assert_eq!(reply.status(), RtspStatus::OK);
    reply
}

fn play(sid: &str) -> RtspRequest {
    control(RtspMethod::Play, "source")
        .header(RtspHeader::Session, sid)
        .unwrap()
        .build()
        .unwrap()
}

async fn start_player<IO: AsyncRead + AsyncWrite + Unpin + Send>(
    session: &mut RtspSession<IO>,
    transport: &str,
) {
    let setup = control(RtspMethod::Setup, "source/control=video")
        .header(RtspHeader::Transport, transport)
        .unwrap()
        .build()
        .unwrap();
    session
        .respond(control(RtspMethod::Describe, "source").build().unwrap())
        .await
        .unwrap();
    session.respond(setup).await.unwrap();
    let request = play(session.engine.session_id().unwrap());
    session.respond(request).await.unwrap();
    assert!(session.engine.is_playing());
}

#[tokio::test]
async fn udp_play_flushes_the_control_response_before_returning_to_media_polling() {
    let center = spawn_stream_center();
    let _source = video_source(&center).await;
    let (io, peer) = tokio::io::duplex(64 * 1024);
    // Without an explicit flush, all three responses stay in the writer.
    let mut session = RtspSession::new(
        center,
        tokio::io::BufStream::new(io),
        "127.0.0.1:50000".parse().unwrap(),
        AdmissionService::local_development(),
    );
    let mut peer = Framed::new(peer, RtspMessageFramed::default());
    start_player(&mut session, "RTP/AVP;unicast;client_port=52000-52001").await;
    assert!(!session.engine.has_pending_outbound());
    for _ in 0..3 {
        let Some(Ok(RtspMessage::Response(res))) =
            tokio::time::timeout(Duration::from_secs(1), peer.next())
                .await
                .expect("PLAY must flush before polling UDP media")
        else {
            panic!("expected an RTSP response");
        };
        assert_eq!(res.status(), RtspStatus::OK);
    }
    session.cleanup_stream_role().await.unwrap();
}

#[derive(Debug)]
struct PlayAuth {
    describe_expiry: Option<tokio::time::Instant>,
}

impl server_utils::auth::Authenticator for PlayAuth {
    fn authenticate<'a>(
        &'a self,
        req: &'a server_utils::auth::AuthRequest<'_>,
    ) -> server_utils::auth::AuthFuture<'a> {
        use server_utils::auth::{AuthCredential, AuthError, Identity};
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
                tokio::time::sleep_until(expiry + Duration::from_millis(100)).await;
            }
            let mut identity = Identity::authenticated("tests", subject.to_owned());
            identity.expires_at = self.describe_expiry.filter(|_| line.method == "DESCRIBE");
            Ok(identity)
        })
    }
}

#[tokio::test]
async fn digest_uses_exact_request_line_and_play_cannot_switch_subjects() {
    let center = spawn_stream_center();
    let _source = video_source(&center).await;
    let mut client = spawn_authenticated_session(
        center.clone(),
        server_utils::auth::AdmissionService::new(
            std::sync::Arc::new(PlayAuth {
                describe_expiry: None,
            }),
            std::sync::Arc::new(server_utils::auth::RequireIdentity),
        ),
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
    let conflicting_setup = control(RtspMethod::Setup, "source/control=video")
        .header(RtspHeader::Transport, PLAY_TRANSPORT)
        .unwrap()
        .header(RtspHeader::Authorization, "Bearer bob")
        .unwrap()
        .build()
        .unwrap();
    assert_eq!(
        send_and_recv_response(&mut client, conflicting_setup)
            .await
            .status(),
        RtspStatus::Forbidden
    );
    let setup = control(RtspMethod::Setup, "source/control=video")
        .header(RtspHeader::Transport, PLAY_TRANSPORT)
        .unwrap()
        .build()
        .unwrap();
    let sid = session_id(&send_and_recv_response(&mut client, setup).await);
    let switch = control(RtspMethod::Play, "source")
        .header(RtspHeader::Session, &sid)
        .unwrap()
        .header(RtspHeader::Authorization, "Bearer bob")
        .unwrap()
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

#[test]
fn request_rejections_preserve_the_source_and_hide_credential_data() {
    use server_utils::{auth::AuthError, params::ParamError};
    use yams_diagnostics::find_source;

    for (error, code) in [
        (AuthError::unauthorized("PRIVATE"), "auth.unauthorized"),
        (AuthError::forbidden("PRIVATE"), "auth.forbidden"),
        (AuthError::unavailable(), "auth.unavailable"),
    ] {
        let wrapped = RtspServerError::from(error.clone());
        assert_eq!(find_source::<AuthError>(&wrapped), Some(&error));
        assert_eq!(wrapped.reason().code(), code);
        assert!(!format!("{wrapped:?} {wrapped}").contains("PRIVATE"));
    }
    let error = RtspServerError::from(ParamError::Duplicate("layer"));
    assert_eq!(
        find_source::<ParamError>(&error),
        Some(&ParamError::Duplicate("layer"))
    );
    assert_eq!(error.reason().code(), "request.duplicate_parameter");
}

#[tokio::test]
async fn half_closed_describe_drains_complete_requests_in_order() {
    let center = spawn_stream_center();
    let publisher = video_source(&center).await;
    for (name, status) in [
        ("missing", RtspStatus::NotFound),
        ("source", RtspStatus::OK),
    ] {
        let (io, mut peer) = tokio::io::duplex(64 * 1024);
        let mut session = RtspSession::new(
            center.clone(),
            io,
            "127.0.0.1:50000".parse().unwrap(),
            AdmissionService::local_development(),
        );
        let pipeline = format!(
            "OPTIONS * RTSP/1.0\r\nCSeq: 1\r\n\r\n\
             DESCRIBE rtsp://127.0.0.1/live/{name} RTSP/1.0\r\nCSeq: 2\r\n\r\n\
             OPTIONS * RTSP/1.0\r\nCSeq: 3\r\n\r\n"
        );
        peer.write_all(pipeline.as_bytes()).await.unwrap();
        peer.shutdown().await.unwrap();
        session.run().await.unwrap();
        drop(session);
        let mut client = Framed::new(peer, RtspMessageFramed::default());
        for (cseq, status) in [(1, RtspStatus::OK), (2, status), (3, RtspStatus::OK)] {
            let Some(Ok(RtspMessage::Response(reply))) = client.next().await else {
                panic!("missing response for {name} CSeq {cseq}");
            };
            assert_eq!(reply.headers().cseq(), Some(cseq));
            assert_eq!(reply.status(), status);
        }
        assert!(client.next().await.is_none());
    }
    publisher.close().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn describe_bounds_cold_lookahead_and_shares_one_fin_deadline() {
    use server_utils::playback::{SourceProvider, SourceReply};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    struct Stalled(Arc<AtomicUsize>);
    impl SourceProvider for Stalled {
        fn retain(
            &self,
            _: &stream_types::PublicationKey,
        ) -> stream_center::errors::StreamCenterResult<Option<server_utils::playback::SourceLease>>
        {
            panic!("initial playback must acquire by authorized stream")
        }

        fn acquire<'a>(
            &'a self,
            _: &'a StreamIdentifier,
            _: stream_types::TrackSelection,
        ) -> SourceReply<'a> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Box::pin(std::future::pending())
        }
    }

    let center = spawn_stream_center();
    for overflow in [false, true] {
        let starts = Arc::new(AtomicUsize::new(0));
        let (io, mut peer) = tokio::io::duplex(64 * 1024);
        let mut session = RtspSession::new(
            center.clone(),
            io,
            "127.0.0.1:50000".parse().unwrap(),
            AdmissionService::local_development(),
        )
        .with_playback(Playback::new(Stalled(starts.clone())));
        peer.write_all(b"DESCRIBE rtsp://localhost/live/out RTSP/1.0\r\nCSeq: 1\r\n\r\n")
            .await
            .unwrap();
        if overflow {
            peer.write_all(&vec![b'x'; TCP_READ_SCRATCH_LEN + 1])
                .await
                .unwrap();
        } else {
            peer.write_all(b"DESCRIBE rtsp://localhost/live/out RTSP/1.0\r\nCSeq: 2\r\n\r\n")
                .await
                .unwrap();
        }
        peer.shutdown().await.unwrap();
        let start = engine_now();
        let result = session.run().await;
        drop(session);
        assert_eq!(starts.load(Ordering::Relaxed), 1);
        if overflow {
            let err = result.unwrap_err();
            assert!(matches!(
                err,
                RtspServerError::PipelineLimit {
                    limit_bytes: TCP_READ_SCRATCH_LEN
                }
            ));
            assert_eq!(err.reason().code(), "rtsp.pipeline_limit");
        } else {
            result.unwrap();
            assert_eq!(engine_now() - start, HALF_CLOSE_GRACE);
            let mut client = Framed::new(peer, RtspMessageFramed::default());
            for cseq in [1, 2] {
                let Some(Ok(RtspMessage::Response(reply))) = client.next().await else {
                    panic!("missing response for CSeq {cseq}");
                };
                assert_eq!(reply.headers().cseq(), Some(cseq));
                assert_eq!(reply.status(), RtspStatus::ServiceUnavailable);
            }
        }
    }
}

#[tokio::test]
async fn describe_preserves_pipelined_control_in_request_order() {
    let center = spawn_stream_center();
    let publisher = video_source(&center).await;
    let (io, mut peer) = tokio::io::duplex(64 * 1024);
    let mut session = RtspSession::new(
        center,
        io,
        "127.0.0.1:50000".parse().unwrap(),
        AdmissionService::local_development(),
    );
    let next = b"OPTIONS * RTSP/1.0\r\nCSeq: 2\r\n\r\n";
    peer.write_all(next).await.unwrap();
    session
        .respond(control(RtspMethod::Describe, "source").build().unwrap())
        .await
        .unwrap();
    assert_eq!(session.engine.buffered_input_len(), next.len());
    session.drain_engine().await.unwrap();
    session.flush_tcp().await.unwrap();
    let mut client = Framed::new(peer, RtspMessageFramed::default());
    for cseq in [1, 2] {
        let RtspMessage::Response(reply) =
            tokio::time::timeout(Duration::from_secs(1), client.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
        else {
            panic!("expected control response")
        };
        assert_eq!(reply.headers().cseq(), Some(cseq));
        assert_eq!(reply.status(), RtspStatus::OK);
    }
    session.cleanup_stream_role().await.unwrap();
    publisher.close().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn describe_holds_one_source_through_play_and_cannot_renew_its_grant() {
    assert_playback_source_lifetime(false).await;
}

#[tokio::test]
async fn multicast_play_retains_the_describe_source_until_teardown() {
    assert_playback_source_lifetime(true).await;
}

async fn assert_playback_source_lifetime(multicast: bool) {
    use server_utils::{
        auth::{AuthFuture, AuthRequest, Authenticator, Identity, RequireIdentity},
        playback::{Playback, SourceLease, SourceProvider, SourceReply},
    };
    use std::sync::Arc;
    use stream_types::TrackSelection;
    use tokio::sync::Semaphore;

    #[derive(Debug)]
    struct Limit(tokio::time::Instant);
    impl Authenticator for Limit {
        fn authenticate<'a>(&'a self, req: &'a AuthRequest<'_>) -> AuthFuture<'a> {
            let mut id = Identity::authenticated("tests", "viewer");
            if req.rtsp.unwrap().method == "DESCRIBE" {
                id.expires_at = Some(self.0);
            }
            Box::pin(async { Ok(id) })
        }
    }
    struct Source(stream_types::PublicationKey, Arc<Semaphore>);
    impl SourceProvider for Source {
        fn retain(
            &self,
            _: &stream_types::PublicationKey,
        ) -> stream_center::errors::StreamCenterResult<Option<server_utils::playback::SourceLease>>
        {
            panic!("initial playback must acquire by authorized stream")
        }

        fn acquire<'a>(
            &'a self,
            stream: &'a StreamIdentifier,
            _: TrackSelection,
        ) -> SourceReply<'a> {
            assert_eq!(stream, &self.0.stream_id);
            Box::pin(async move {
                Ok(Some(SourceLease::new(
                    self.0.clone(),
                    self.1.clone().try_acquire_owned().unwrap(),
                )))
            })
        }
    }
    let center = spawn_stream_center();
    let publisher = video_source(&center).await;
    let (io, _peer) = tokio::io::duplex(64 * 1024);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let auth = AdmissionService::new(Arc::new(Limit(deadline)), Arc::new(RequireIdentity));
    let slot = Arc::new(Semaphore::new(1));
    let mut session =
        RtspSession::new(center.clone(), io, "127.0.0.1:50000".parse().unwrap(), auth)
            .with_playback(Playback::new(Source(publisher.key().clone(), slot.clone())));
    session
        .respond(control(RtspMethod::Describe, "source").build().unwrap())
        .await
        .unwrap();
    assert_eq!(slot.available_permits(), 0);
    assert_eq!(
        center.describe(&test_id()).await.unwrap().subscriber_count,
        0
    );
    session.cleanup_stream_role().await.unwrap();
    assert_eq!(slot.available_permits(), 1);
    let stop = tokio_util::sync::CancellationToken::new();
    let registry = if multicast {
        let cfg = crate::multicast::RtspMulticastConfig::try_new(
            "239.255.92.1".parse().unwrap(),
            1.try_into().unwrap(),
            26400,
            1,
            std::net::Ipv4Addr::LOCALHOST,
            true,
        )
        .unwrap();
        let registry = crate::multicast::MulticastRegistry::new(cfg, center.clone(), stop.clone());
        session = session.with_multicast(registry.clone());
        start_player(&mut session, "RTP/AVP;multicast").await;
        Some(registry)
    } else {
        start_player(&mut session, PLAY_TRANSPORT).await;
        None
    };
    assert_eq!(session.expires_at, Some(deadline));
    assert_eq!(slot.available_permits(), 0);
    if !multicast {
        assert_eq!(
            center.describe(&test_id()).await.unwrap().subscriber_count,
            1
        );
    }
    session.cleanup_stream_role().await.unwrap();
    assert_eq!(slot.available_permits(), 1);
    stop.cancel();
    if let Some(registry) = registry {
        registry.drain().await;
    }
    publisher.close().await.unwrap();
}

#[tokio::test]
async fn expired_describe_during_play_returns_forbidden_and_releases_setup() {
    let center = spawn_stream_center();
    let _source = video_source(&center).await;
    let mut client = spawn_authenticated_session(
        center.clone(),
        server_utils::auth::AdmissionService::new(
            std::sync::Arc::new(PlayAuth {
                describe_expiry: Some(tokio::time::Instant::now() + Duration::from_millis(250)),
            }),
            std::sync::Arc::new(server_utils::auth::RequireIdentity),
        ),
    );
    let sid = session_id(&setup_player(&mut client, PLAY_TRANSPORT).await);
    for expected in [RtspStatus::Forbidden, RtspStatus::SessionNotFound] {
        assert_eq!(
            send_and_recv_response(&mut client, play(&sid))
                .await
                .status(),
            expected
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
    let transport = setup.headers().transport().unwrap();
    let ports = transport
        .unicast_ports(transport.server_port.unwrap(), setup.version())
        .unwrap();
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
        RtspStatus::ServiceUnavailable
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

#[tokio::test(start_paused = true)]
async fn idle_recording_releases_publication_after_last_valid_keepalive() {
    let center = spawn_stream_center();
    let mut client = spawn_rtsp_session(center.clone());
    let announce = control(RtspMethod::Announce, "source")
        .body(rtsp_formats::header::ContentType::Sdp, TEST_SDP.to_owned())
        .build()
        .unwrap();
    assert_eq!(
        send_and_recv_response(&mut client, announce).await.status(),
        RtspStatus::OK
    );
    let setup = control(RtspMethod::Setup, "source/streamid=0")
        .header(RtspHeader::Transport, RECORD_TRANSPORT)
        .unwrap()
        .build()
        .unwrap();
    let reply = send_and_recv_response(&mut client, setup).await;
    assert!(
        reply
            .headers()
            .get_unique(RtspHeader::Session)
            .unwrap()
            .contains("timeout=60")
    );
    let sid = session_id(&reply);
    let session_request = |method, sid: &str| {
        control(method, "source")
            .header(RtspHeader::Session, sid)
            .unwrap()
            .build()
            .unwrap()
    };
    let record = session_request(RtspMethod::Record, &sid);
    assert_eq!(
        send_and_recv_response(&mut client, record).await.status(),
        RtspStatus::OK
    );
    tokio::time::advance(Duration::from_secs(45)).await;
    let keepalive = session_request(RtspMethod::GetParameter, &sid);
    assert_eq!(
        send_and_recv_response(&mut client, keepalive)
            .await
            .status(),
        RtspStatus::OK
    );
    tokio::time::advance(Duration::from_secs(30)).await;
    let invalid = session_request(RtspMethod::GetParameter, "other");
    assert_eq!(
        send_and_recv_response(&mut client, invalid).await.status(),
        RtspStatus::SessionNotFound
    );
    assert!(center.describe(&test_id()).await.is_ok());
    tokio::time::advance(Duration::from_secs(31)).await;
    tokio::time::timeout(Duration::from_secs(1), async {
        while let Some(msg) = client.next().await {
            assert!(matches!(msg.unwrap(), RtspMessage::Interleaved(_)));
        }
    })
    .await
    .expect("an idle publisher must release its connection");
    assert!(matches!(
        center.describe(&test_id()).await,
        Err(StreamCenterError::StreamNotFound(_))
    ));
}

#[tokio::test]
async fn shutdown_during_teardown_waits_for_the_submitted_role_release() {
    use tokio_util::sync::CancellationToken;

    let center = spawn_stream_center();
    let source = video_source(&center).await;
    let (server, client) = tokio::io::duplex(64 * 1024);
    let mut session = RtspSession::new(
        center.clone(),
        server,
        "127.0.0.1:50000".parse().unwrap(),
        AdmissionService::local_development(),
    );
    start_player(&mut session, PLAY_TRANSPORT).await;
    let ActiveRtspRole::Playing(subscription) = &session.role else {
        panic!("PLAY must own a subscription");
    };
    let lifetime = subscription.lifetime();
    let teardown = control(RtspMethod::TearDown, "source")
        .header(RtspHeader::Session, session.engine.session_id().unwrap())
        .unwrap()
        .build()
        .unwrap();
    let mut client = Framed::new(client, RtspMessageFramed::default());
    client.send(RtspMessage::Request(teardown)).await.unwrap();

    let stop = CancellationToken::new();
    let mut serving = Box::pin(crate::server::serve_session(session, stop.clone()));
    tokio::task::yield_now().await;
    assert!(lifetime.is_active());
    assert!(futures::poll!(&mut serving).is_pending());
    assert!(
        !lifetime.is_active(),
        "TEARDOWN must have submitted the release"
    );
    stop.cancel();
    assert!(
        futures::poll!(&mut serving).is_pending(),
        "shutdown lost the in-flight release"
    );
    tokio::time::timeout(Duration::from_secs(1), serving)
        .await
        .unwrap();
    assert!(matches!(
        futures::poll!(Box::pin(lifetime.released())),
        std::task::Poll::Ready(Ok(()))
    ));
    assert!(
        center
            .describe(&test_id())
            .await
            .unwrap()
            .subscribers
            .is_empty()
    );
    source.close().await.unwrap();
}

#[tokio::test]
async fn shutdown_during_role_cleanup_keeps_the_session_failure_and_waits_for_release() {
    use tokio_util::sync::CancellationToken;

    let center = spawn_stream_center();
    let source = video_source(&center).await;
    let (server, mut client) = tokio::io::duplex(64 * 1024);
    let mut session = RtspSession::new(
        center.clone(),
        server,
        "127.0.0.1:50000".parse().unwrap(),
        AdmissionService::local_development(),
    );
    start_player(&mut session, PLAY_TRANSPORT).await;
    let ActiveRtspRole::Playing(subscription) = &session.role else {
        panic!("PLAY must own a subscription");
    };
    let lifetime = subscription.lifetime();
    client
        .write_all(b"OPTIONS * RTSP/1.0\r\nAuthorization: PRIVATE\r\n")
        .await
        .unwrap();
    client.shutdown().await.unwrap();

    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);
    let stop = CancellationToken::new();
    let mut serving = Box::pin(crate::server::serve_session(session, stop.clone()));
    tokio::task::yield_now().await;
    assert!(lifetime.is_active());

    // On the current-thread runtime the center cannot acknowledge the close
    // until this test yields. Poll both sides of cancellation in that gap.
    assert!(futures::poll!(&mut serving).is_pending());
    assert!(!lifetime.is_active());
    assert!(logs.contents().contains("rtsp.truncated"));
    stop.cancel();
    assert!(futures::poll!(&mut serving).is_pending());
    tokio::time::timeout(Duration::from_secs(1), serving)
        .await
        .unwrap();
    assert!(
        center
            .describe(&test_id())
            .await
            .unwrap()
            .subscribers
            .is_empty()
    );
    let output = logs.contents();
    assert_eq!(output.matches("rtsp.session").count(), 1, "{output}");
    assert!(!output.contains("PRIVATE"));
    source.close().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn setup_deadline_and_truncated_input_are_distinct() {
    for partial in [false, true] {
        let (server, mut client) = tokio::io::duplex(1024);
        let mut session = RtspSession::new(
            spawn_stream_center(),
            server,
            "127.0.0.1:50000".parse().unwrap(),
            AdmissionService::local_development(),
        );
        if partial {
            client.write_all(b"OPTIONS * RTSP/1.0\r\n").await.unwrap();
            client.shutdown().await.unwrap();
        }
        let error = session.run().await.unwrap_err();
        if !partial {
            let report =
                yams_diagnostics::DiagnosticReport::capture(&error).with_fallback(error.reason());
            assert_eq!(report.code(), "rtsp.timeout");
            assert_eq!(report.frames()[0].operation(), "rtsp.setup");
            assert!(report.frames()[0].location().file().ends_with("session.rs"));
        }
        let crate::errors::RtspServerError::IoError(err) = error else {
            panic!("{error:?}")
        };
        assert_eq!(
            err.kind(),
            if partial {
                io::ErrorKind::UnexpectedEof
            } else {
                io::ErrorKind::TimedOut
            }
        );
    }
}

#[tokio::test(start_paused = true)]
async fn udp_driver_delays_around_deadline_correlate_missing_sequence_and_continue_control() {
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        video::{VideoCodecCommon, VideoFrameInfo, VideoFrameUnit},
    };

    let obs_hub = observability::ObservabilityHub::with_defaults();
    let center = spawn_stream_center();
    let source = video_source(&center).await;

    let peer_rtp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let peer_rtcp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let transport = format!(
        "RTP/AVP;unicast;client_port={}-{}",
        peer_rtp.local_addr().unwrap().port(),
        peer_rtcp.local_addr().unwrap().port()
    );

    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let session_obs = RtspSessionObs::register_with_id(
        &obs_hub,
        "obs-udp-153".to_owned(),
        "127.0.0.1:50000".parse().unwrap(),
    );
    let mut session = RtspSession::new(
        center.clone(),
        server_io,
        "127.0.0.1:50000".parse().unwrap(),
        AdmissionService::local_development(),
    )
    .with_observability(session_obs);
    let mut client = Framed::new(client_io, RtspMessageFramed::default());

    start_player(&mut session, &transport).await;
    // Drain the DESCRIBE / SETUP / PLAY responses already flushed into client_io.
    for _ in 0..3 {
        let Some(Ok(RtspMessage::Response(res))) = client.next().await else {
            panic!("expected setup/play response");
        };
        assert_eq!(res.status(), RtspStatus::OK);
    }
    let rtsp_sid = session.engine.session_id().unwrap().to_owned();

    let make_vp8_kf = |ts_ms: u64| MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::VP8,
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_ms(ts_ms),
        ),
        payload: VideoFrameUnit::Vp8 {
            frame: Bytes::from_static(&[
                0x10, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xF0, 0x00,
            ]),
        },
    };

    // 1. Controlled driver delay just BELOW the 250ms deadline (240ms) delivers the packet.
    session
        .engine
        .push_egress_frame(super::engine_now(), make_vp8_kf(0))
        .unwrap();
    tokio::time::advance(Duration::from_millis(240)).await;
    {
        let mut driving = Box::pin(session.drive());
        assert!(futures::poll!(&mut driving).is_pending());
    }
    let mut rtp_buf = [0u8; 2048];
    let len_1 = tokio::time::timeout(Duration::from_secs(1), peer_rtp.recv(&mut rtp_buf))
        .await
        .expect("240ms (< 250ms) packet must be sent")
        .unwrap();
    let pkt_1 = RtpTrivialPacket::decode_exact(Bytes::copy_from_slice(&rtp_buf[..len_1])).unwrap();
    let seq_1 = pkt_1.header.sequence_number;

    // 2. Controlled driver delay PAST the 250ms deadline (260ms) expires in queue exactly once.
    session
        .engine
        .push_egress_frame(super::engine_now(), make_vp8_kf(40))
        .unwrap();
    tokio::time::advance(Duration::from_millis(260)).await;
    {
        let mut driving = Box::pin(session.drive());
        assert!(futures::poll!(&mut driving).is_pending());
    }
    tokio::task::yield_now().await;
    assert_eq!(
        peer_rtp.try_recv(&mut rtp_buf).unwrap_err().kind(),
        io::ErrorKind::WouldBlock,
        "expired datagram must never be transmitted to the peer"
    );

    session.engine.sync_all_obs(super::engine_now());
    let report = obs_hub
        .get_node(Some("rtsp_session"), "obs-udp-153", false)
        .unwrap();
    let track_media = &report.snapshot["tracks"][0]["media"];
    assert_eq!(track_media["rtp"]["packets_tx"], 1);
    assert_eq!(track_media["udp_drops"]["queue_expired"], 1);
    assert_eq!(track_media["udp_drops"]["send_timeout"], 0);
    let missing_seq = seq_1.wrapping_add(1);
    assert_eq!(
        track_media["udp_drops"]["last_drop"]["sequence_number"],
        u64::from(missing_seq)
    );
    assert_eq!(
        track_media["udp_drops"]["last_drop"]["reason"],
        "queue_expired"
    );
    assert_eq!(track_media["udp_drops"]["last_drop"]["queue_age_ms"], 260);

    let events = obs_hub
        .read_events(&observability::EventQuery {
            domain: Some("rtsp".to_owned()),
            ..Default::default()
        })
        .events;
    let drop_ev = events
        .iter()
        .find(|ev| ev.kind == "rtsp.udp_dropped")
        .expect("rtsp.udp_dropped event recorded");
    assert_eq!(drop_ev.node.as_deref(), Some("obs-udp-153"));
    assert_eq!(drop_ev.fields["session_id"], "obs-udp-153");
    assert_eq!(drop_ev.fields["rtsp_session_id"], rtsp_sid);
    assert_eq!(drop_ev.fields["media_type"], "video");
    assert_eq!(drop_ev.fields["seq"], u64::from(missing_seq));

    // 3. Subsequent live RTP traffic from StreamCenter and RTSP TCP control still progress.
    let session_task = tokio::spawn(async move {
        let _ = session.run().await;
    });
    source.send(make_vp8_kf(80)).await.unwrap();
    let len_3 = tokio::time::timeout(Duration::from_secs(1), peer_rtp.recv(&mut rtp_buf))
        .await
        .expect("subsequent RTP delivered")
        .unwrap();
    let pkt_3 = RtpTrivialPacket::decode_exact(Bytes::copy_from_slice(&rtp_buf[..len_3])).unwrap();
    assert_eq!(
        pkt_3.header.sequence_number,
        missing_seq.wrapping_add(1),
        "receiver gap matches the exact sequence number recorded in udp_drops"
    );

    let keepalive = control(RtspMethod::GetParameter, "source")
        .header(RtspHeader::Session, &rtsp_sid)
        .unwrap()
        .build()
        .unwrap();
    assert_eq!(
        send_and_recv_response(&mut client, keepalive)
            .await
            .status(),
        RtspStatus::OK
    );

    let after_report = obs_hub
        .get_node(Some("rtsp_session"), "obs-udp-153", false)
        .unwrap();
    let after_media = &after_report.snapshot["tracks"][0]["media"];
    assert_eq!(after_media["rtp"]["packets_tx"], 2);
    assert_eq!(after_media["udp_drops"]["queue_expired"], 1);

    let teardown = control(RtspMethod::TearDown, "source")
        .header(RtspHeader::Session, &rtsp_sid)
        .unwrap()
        .build()
        .unwrap();
    assert_eq!(
        send_and_recv_response(&mut client, teardown).await.status(),
        RtspStatus::OK
    );
    drop(client);
    session_task.await.unwrap();
    source.close().await.unwrap();
}
