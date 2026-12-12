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
use tokio::io::DuplexStream;
use tokio_util::{bytes::Bytes, codec::Framed};
use wire_codec::{WireDecode, WireEncode};

use super::*;
use crate::middleware::response_header_appender::ResponseHeaderAppender;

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

fn spawn_stream_center() -> UnboundedSender<StreamCenterEvent> {
    let mut center = StreamCenter::new();
    let tx = center.get_event_sender();
    tokio::spawn(async move {
        let _ = center.run().await;
    });
    tx
}

fn spawn_rtsp_session(
    stream_center_tx: UnboundedSender<StreamCenterEvent>,
) -> Framed<DuplexStream, RtspMessageFramed> {
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let mut session = RtspSession::new(
        stream_center_tx,
        server_io,
        "127.0.0.1:50000".parse().unwrap(),
    )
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

    let id = StreamIdentifier {
        app: "live".into(),
        stream_name: "tcp_test".into(),
    };
    tokio::time::timeout(Duration::from_secs(3), async {
        while StreamCenter::describe(&stream_center_tx, &id)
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rtsp_observability_introspection_and_topology() {
    let (obs_hub, _layer) = observability::ObservabilityHub::with_defaults();
    let mut center = StreamCenter::with_observability(obs_hub.clone());
    let stream_center_tx = center.get_event_sender();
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
        .body(TEST_SDP.to_owned())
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
            "rtsp://127.0.0.1:8554/live/obs_rtsp/streamid=0"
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
