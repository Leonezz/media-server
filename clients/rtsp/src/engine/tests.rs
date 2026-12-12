use std::{
    net::Ipv4Addr,
    time::{SystemTime, UNIX_EPOCH},
};

use client_utils::tap::{MemoryTap, TapQosEvent};
use codec_common::{
    FrameType, MediaFrameTimestamp,
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit, Vp8VideoConfig},
};
use media_core::MediaFrame;
use rtp_adapter::engine::RtpEgressTrackEngine;
use rtp_formats::rtcp::{
    RtcpPacket,
    compound_packet::RtcpCompoundPacket,
    feedback::{RtcpFeedbackPacket, RtcpPliPacket},
};
use rtsp_formats::{
    consts::status::RtspStatus, header::RtspHeader, interleaved::RtspInterleavedPacket,
    response::RtspResponse,
};
use sdp_formats::attributes::rtpmap::RtpMap;
use tokio_util::codec::Encoder;

use super::*;
use crate::errors::RtspClientError;

fn drain_client_messages(engine: &mut RtspClientEngine, now: Instant) -> Vec<RtspMessage> {
    let mut raw = BytesMut::from(engine.out_buf());
    engine.on_outbound_written(now, raw.len());
    let mut codec = RtspMessageFramed;
    let mut out = Vec::new();
    while let Some(msg) = codec.decode(&mut raw).unwrap() {
        out.push(msg);
    }
    assert!(raw.is_empty());
    out
}

fn encode_server_msg(msg: RtspMessage) -> BytesMut {
    let mut dst = BytesMut::new();
    RtspMessageFramed.encode(msg, &mut dst).unwrap();
    dst
}

#[test]
fn only_matching_final_responses_advance_the_dialog() {
    let now = Instant::now();
    let mut engine = RtspClientEngine::new_play(
        RtspTargetUrl::parse("rtsp://127.0.0.1/live/sample").unwrap(),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        RtspClientEngineConfig::default(),
        ClockAnchor::new(now, UNIX_EPOCH),
        now,
    );
    let mut tap = MemoryTap::new();
    engine.step(now, &mut tap).unwrap();
    drain_client_messages(&mut engine, now);
    let options = b"RTSP/1.0 200 OK\r\nCSeq: 1\r\n\r\n";
    engine.feed_inbound(now, options);
    engine.step(now, &mut tap).unwrap();
    assert_eq!(engine.phase(), RtspClientPhase::WaitingDescribe);
    drain_client_messages(&mut engine, now);

    for reply in [
        options.as_slice(),
        b"RTSP/1.0 401 Unauthorized\r\nCSeq: 9\r\n\r\n",
        b"RTSP/1.0 200 OK\r\n\r\n",
        b"RTSP/1.0 200 OK\r\nCSeq: 2\r\nCSeq: 9\r\n\r\n",
        b"RTSP/1.0 100 Continue\r\nCSeq: 2\r\n\r\n",
    ] {
        engine.feed_inbound(now, reply);
        assert!(engine.step(now, &mut tap).unwrap().is_none());
        assert_eq!(engine.phase(), RtspClientPhase::WaitingDescribe);
        assert!(engine.out_buf().is_empty());
    }
    engine.feed_inbound(now, b"RTSP/1.0 404 Not Found\r\nCSeq: 2\r\n\r\n");
    assert!(matches!(
        engine.step(now, &mut tap),
        Err(RtspClientError::UnexpectedStatus {
            method: "DESCRIBE",
            ..
        })
    ));
}

#[test]
fn sans_io_tcp_play_digest_auth_multifragment_frame_lineage_and_keepalive() {
    let t0 = Instant::now();
    let anchor = ClockAnchor::new(t0, UNIX_EPOCH + Duration::from_secs(1_750_000_000));
    let target = RtspTargetUrl::parse("rtsp://alice:secret123@127.0.0.1:8554/live/vp8").unwrap();
    let mut tap = MemoryTap::new();
    let mut engine = RtspClientEngine::new_play(
        target,
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        RtspClientEngineConfig::default(),
        anchor,
        t0,
    );

    // 1. Engine emits OPTIONS (CSeq=1)
    assert!(engine.step(t0, &mut tap).unwrap().is_none());
    let msgs = drain_client_messages(&mut engine, t0);
    assert_eq!(msgs.len(), 1);
    match &msgs[0] {
        RtspMessage::Request(r) => assert_eq!(r.method(), RtspMethod::Options),
        other => panic!("expected OPTIONS request, got {other:?}"),
    }

    let options_ok = RtspResponse::builder(RtspStatus::OK)
        .header(RtspHeader::CSeq, "1")
        .unwrap()
        .header(
            RtspHeader::Public,
            "OPTIONS,DESCRIBE,SETUP,PLAY,GET_PARAMETER,TEARDOWN",
        )
        .unwrap()
        .build()
        .unwrap();
    engine.feed_inbound(t0, &encode_server_msg(RtspMessage::Response(options_ok)));
    assert!(engine.step(t0, &mut tap).unwrap().is_none());

    // 2. Engine emits unauthenticated DESCRIBE (CSeq=2); server replies 401 Digest SHA-256
    let msgs = drain_client_messages(&mut engine, t0);
    assert_eq!(msgs.len(), 1);
    match &msgs[0] {
        RtspMessage::Request(r) => {
            assert_eq!(r.method(), RtspMethod::Describe);
            assert!(!r.headers().contains(RtspHeader::Authorization));
        }
        other => panic!("expected DESCRIBE, got {other:?}"),
    }

    let chal_401 = RtspResponse::builder(RtspStatus::Unauthorized)
        .header(RtspHeader::CSeq, "2")
        .unwrap()
        .header(
            RtspHeader::WWWAuthenticate,
            r#"Digest realm="yams", nonce="n12345", algorithm=SHA-256, qop="auth""#,
        )
        .unwrap()
        .build()
        .unwrap();
    engine.feed_inbound(t0, &encode_server_msg(RtspMessage::Response(chal_401)));
    assert!(engine.step(t0, &mut tap).unwrap().is_none());

    // Engine automatically retries DESCRIBE (CSeq=3) with RFC 7616 SHA-256 Digest Authorization!
    let msgs = drain_client_messages(&mut engine, t0);
    assert_eq!(msgs.len(), 1);
    match &msgs[0] {
        RtspMessage::Request(r) => {
            assert_eq!(r.method(), RtspMethod::Describe);
            assert_eq!(r.headers().cseq(), Some(3));
            let auth = r
                .headers()
                .get_unique(RtspHeader::Authorization)
                .expect("Digest Authorization header attached");
            assert!(auth.contains("algorithm=SHA-256"));
            assert!(auth.contains("nc=00000001"));
        }
        other => panic!("expected authenticated DESCRIBE retry, got {other:?}"),
    }

    // Repeated challenge for the original request must not consume its retry.
    engine.feed_inbound(t0, b"RTSP/1.0 401 Unauthorized\r\nCSeq: 2\r\n\r\n");
    assert!(engine.step(t0, &mut tap).unwrap().is_none());
    assert!(engine.out_buf().is_empty());

    let sdp_body = "v=0\r\n\
o=- 0 0 IN IP4 0.0.0.0\r\n\
s=live/vp8\r\n\
t=0 0\r\n\
a=control:*\r\n\
m=video 0 RTP/AVP 96\r\n\
a=rtpmap:96 VP8/90000\r\n\
a=control:control=video\r\n";
    let describe_ok = RtspResponse::builder(RtspStatus::OK)
        .header(RtspHeader::CSeq, "3")
        .unwrap()
        .header(RtspHeader::ContentBase, "rtsp://127.0.0.1:8554/live/vp8")
        .unwrap()
        .body(rtsp_formats::header::ContentType::Sdp, sdp_body.to_owned())
        .build()
        .unwrap();
    // Feed DESCRIBE 200 OK 1 byte at a time to prove split-byte framing invariance!
    for b in encode_server_msg(RtspMessage::Response(describe_ok)) {
        engine.feed_inbound(t0, &[b]);
        let _ = engine.step(t0, &mut tap).unwrap();
    }

    // 3. Engine emits SETUP (CSeq=4) on /live/vp8/control=video with cached Digest nc=00000002
    let msgs = drain_client_messages(&mut engine, t0);
    assert_eq!(msgs.len(), 1);
    match &msgs[0] {
        RtspMessage::Request(r) => {
            assert_eq!(r.method(), RtspMethod::Setup);
            assert_eq!(
                r.uri().unwrap().as_str(),
                "rtsp://127.0.0.1:8554/live/vp8/control=video"
            );
            let auth = r.headers().get_unique(RtspHeader::Authorization).unwrap();
            assert!(auth.contains("nc=00000002"));
        }
        other => panic!("expected SETUP, got {other:?}"),
    }

    let setup_ok = RtspResponse::builder(RtspStatus::OK)
        .header(RtspHeader::CSeq, "4")
        .unwrap()
        .header(
            RtspHeader::Transport,
            "RTP/AVP/TCP; unicast; interleaved=0-1; ssrc=DEADBEEF",
        )
        .unwrap()
        .header(RtspHeader::Session, "sess-abc;timeout=10")
        .unwrap()
        .build()
        .unwrap();
    engine.feed_inbound(t0, &encode_server_msg(RtspMessage::Response(setup_ok)));
    let ev = engine.step(t0, &mut tap).unwrap();
    assert!(matches!(
        ev,
        Some(RtspClientEvent::TrackSetupCompleted { .. })
    ));
    assert!(engine.step(t0, &mut tap).unwrap().is_none());

    // 4. Engine emits PLAY (CSeq=5)
    let msgs = drain_client_messages(&mut engine, t0);
    assert_eq!(msgs.len(), 1);
    let play_ok = RtspResponse::builder(RtspStatus::OK)
        .header(RtspHeader::CSeq, "5")
        .unwrap()
        .header(RtspHeader::Session, "sess-abc")
        .unwrap()
        .build()
        .unwrap();
    engine.feed_inbound(t0, &encode_server_msg(RtspMessage::Response(play_ok)));
    let ev = engine.step(t0, &mut tap).unwrap();
    assert!(matches!(
        ev,
        Some(RtspClientEvent::PlayStarted {
            tracks_count: 1,
            ..
        })
    ));

    // 5. Packetize a 700-byte VP8 keyframe with MTU=300 into 3 RTP packets, deliver out-of-order
    //    (pkt 0, pkt 2 -> triggers SequenceGap, then pkt 1 -> reassembles 3-packet keyframe!)
    let rtpmap = RtpMap {
        payload_type: 96,
        encoding_name: "VP8".to_owned(),
        clock_rate: 90_000,
        encoding_params: None,
    };
    let mut server_egress =
        RtpEgressTrackEngine::from_sdp(0xDEAD_BEEF, &rtpmap, None, 300).unwrap();
    let mut raw_vp8 = vec![0x10, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xF0, 0x00];
    raw_vp8.resize(700, 0x42);
    let kf = MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::VP8,
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_ms(33),
        ),
        payload: VideoFrameUnit::Vp8 {
            frame: Bytes::from(raw_vp8.clone()),
        },
    };
    let pkts = server_egress.packetize_frame(kf).unwrap();
    assert_eq!(pkts.len(), 3);

    for idx in [0usize, 2, 1] {
        let wire = encode_server_msg(RtspMessage::Interleaved(
            RtspInterleavedPacket::try_new(0, pkts[idx].encode_to_bytes().unwrap()).unwrap(),
        ));
        engine.feed_inbound(t0 + Duration::from_millis(10), &wire);
    }

    let mut received_frames = Vec::new();
    while let Some(ev) = engine
        .step(t0 + Duration::from_millis(10), &mut tap)
        .unwrap()
    {
        if let RtspClientEvent::MediaFrame(item) = ev {
            received_frames.push(item);
        }
    }
    // In-band VideoConfig + coded VP8 KeyFrame
    assert_eq!(received_frames.len(), 2);
    assert!(received_frames[1].frame.is_video_key_frame());

    // Verify WireTap captured SequenceGap AND 3-packet FrameLineage in exact sequence order!
    let events = tap.snapshot();
    assert!(events.iter().any(|(_, e)| matches!(
        e,
        TapEvent::Qos(TapQosEvent::SequenceGap { track_key: 0, .. })
    )));
    let kf_lineage = events
        .iter()
        .find_map(|(_, e)| match e {
            TapEvent::Qos(TapQosEvent::FrameLineage {
                frame_seq,
                units,
                missing_fragments,
                is_keyframe: true,
            }) if *frame_seq == received_frames[1].frame_seq => {
                Some((units.clone(), *missing_fragments))
            }
            _ => None,
        })
        .expect("keyframe FrameLineage recorded");
    assert_eq!(kf_lineage.0.len(), 3);
    assert_eq!(kf_lineage.1, 0);

    // 6. At t0 + 5s (0.5 * timeout=10s), engine emits both RTCP RR (channel 1) and GET_PARAMETER keepalive!
    assert!(
        engine
            .handle_timeout(t0 + Duration::from_secs(5), 1.0, &mut tap)
            .unwrap()
            .is_none()
    );
    let due_msgs = drain_client_messages(&mut engine, t0 + Duration::from_secs(5));
    assert!(due_msgs.iter().any(|m| matches!(
        m,
        RtspMessage::Interleaved(RtspInterleavedPacket { channel_id: 1, .. })
    )));
    assert!(due_msgs.iter().any(|m| matches!(
        m,
        RtspMessage::Request(r) if r.method() == RtspMethod::GetParameter
    )));

    // A lost reply cannot suppress all future heartbeats, even while RTP is flowing.
    let now = t0 + Duration::from_secs(10);
    engine.feed_inbound(now, b"RTSP/1.0 200 OK\r\nCSeq: 5\r\n\r\n");
    assert!(engine.step(now, &mut tap).unwrap().is_none());
    engine.handle_timeout(now, 1.0, &mut tap).unwrap();
    assert!(drain_client_messages(&mut engine, now).iter().any(|msg| matches!(
        msg, RtspMessage::Request(r) if r.method() == RtspMethod::GetParameter && r.headers().cseq() == Some(7)
    )));

    // TEARDOWN supersedes the keepalive. Its delayed reply cannot close the dialog.
    let now = t0 + Duration::from_secs(11);
    engine.initiate_teardown(now, &mut tap).unwrap();
    drain_client_messages(&mut engine, now);
    engine.feed_inbound(now, b"RTSP/1.0 200 OK\r\nCSeq: 7\r\n\r\n");
    assert!(engine.step(now, &mut tap).unwrap().is_none());
    assert_eq!(engine.phase(), RtspClientPhase::WaitingTeardown);
    engine.feed_inbound(now, b"RTSP/1.0 200 OK\r\nCSeq: 8\r\n\r\n");
    assert!(matches!(
        engine.step(now, &mut tap).unwrap(),
        Some(RtspClientEvent::TeardownCompleted)
    ));
}

#[test]
fn sans_io_udp_with_tcp_fallback_and_publish_pli_feedback() {
    let t0 = Instant::now();
    let anchor = ClockAnchor::new(t0, SystemTime::now());
    let target = RtspTargetUrl::parse("rtsp://127.0.0.1:8554/live/pub").unwrap();
    let tracks = RtspPublishTracks::new(Some(VideoConfig::Vp8(Vp8VideoConfig::default())), None);
    let cfg = RtspClientEngineConfig {
        transport: RtspTransportPreference::UdpWithTcpFallback,
        send_options: false,
        rtp_mtu: 300,
        ..Default::default()
    };
    let mut tap = MemoryTap::new();
    let mut engine = RtspClientEngine::new_publish(
        target,
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        &tracks,
        cfg,
        anchor,
        t0,
    )
    .unwrap();

    // 1. ANNOUNCE
    assert!(engine.step(t0, &mut tap).unwrap().is_none());
    let _ = drain_client_messages(&mut engine, t0);
    let announce_ok = RtspResponse::builder(RtspStatus::OK)
        .header(RtspHeader::CSeq, "1")
        .unwrap()
        .build()
        .unwrap();
    engine.feed_inbound(t0, &encode_server_msg(RtspMessage::Response(announce_ok)));

    // 2. Engine asks for UDP ports -> provide ports -> server rejects UDP with 461 -> engine falls back to TCP!
    let ev = engine.step(t0, &mut tap).unwrap();
    assert!(matches!(
        ev,
        Some(RtspClientEvent::NeedUdpPorts { track_index: 0 })
    ));
    engine
        .provide_udp_ports(
            t0,
            0,
            (
                "127.0.0.1:50000".parse().unwrap(),
                "127.0.0.1:50001".parse().unwrap(),
            ),
            &mut tap,
        )
        .unwrap();
    let udp_setup = drain_client_messages(&mut engine, t0);
    match &udp_setup[0] {
        RtspMessage::Request(r) => {
            let th = r.headers().transport().unwrap();
            assert!(th.profile.unwrap().is_udp());
        }
        other => panic!("expected UDP SETUP, got {other:?}"),
    }

    let reject_461 = RtspResponse::builder(RtspStatus::UnsupportedTransport)
        .header(RtspHeader::CSeq, "2")
        .unwrap()
        .build()
        .unwrap();
    engine.feed_inbound(t0, &encode_server_msg(RtspMessage::Response(reject_461)));
    let ev = engine.step(t0, &mut tap).unwrap();
    assert!(matches!(
        ev,
        Some(RtspClientEvent::UdpFallbackToTcp { track_index: 0 })
    ));

    let tcp_setup = drain_client_messages(&mut engine, t0);
    match &tcp_setup[0] {
        RtspMessage::Request(r) => {
            let th = r.headers().transport().unwrap();
            assert!(th.profile.unwrap().is_tcp());
            assert_eq!(th.interleaved, Some((0, 1)));
        }
        other => panic!("expected fallback TCP SETUP, got {other:?}"),
    }

    engine.feed_inbound(t0, b"RTSP/1.0 461 Unsupported Transport\r\nCSeq: 2\r\n\r\n");
    assert!(engine.step(t0, &mut tap).unwrap().is_none());

    let setup_ok = RtspResponse::builder(RtspStatus::OK)
        .header(RtspHeader::CSeq, "3")
        .unwrap()
        .header(
            RtspHeader::Transport,
            "RTP/AVP/TCP;unicast;interleaved=0-1;mode=RECORD",
        )
        .unwrap()
        .header(RtspHeader::Session, "pub-sess")
        .unwrap()
        .build()
        .unwrap();
    engine.feed_inbound(t0, &encode_server_msg(RtspMessage::Response(setup_ok)));
    let _ = engine.step(t0, &mut tap).unwrap();
    let _ = drain_client_messages(&mut engine, t0); // RECORD

    let record_ok = RtspResponse::builder(RtspStatus::OK)
        .header(RtspHeader::CSeq, "4")
        .unwrap()
        .header(RtspHeader::Session, "pub-sess")
        .unwrap()
        .build()
        .unwrap();
    engine.feed_inbound(t0, &encode_server_msg(RtspMessage::Response(record_ok)));
    let ev = engine.step(t0, &mut tap).unwrap();
    assert!(matches!(ev, Some(RtspClientEvent::PublishStarted { .. })));

    // 3. Push a 700B VP8 keyframe -> splits into 3 interleaved RTP packets + 3-unit FrameLineage
    let mut raw_vp8 = vec![0x10, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xF0, 0x00];
    raw_vp8.resize(700, 0x77);
    engine
        .push_media_frame(
            t0,
            MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::VP8,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_ms(40),
                ),
                payload: VideoFrameUnit::Vp8 {
                    frame: Bytes::from(raw_vp8),
                },
            },
            &mut tap,
        )
        .unwrap();
    let rtp_msgs = drain_client_messages(&mut engine, t0);
    assert_eq!(rtp_msgs.len(), 3);

    // 4. Server sends RTCP PLI on channel 1 -> engine emits KeyFrameRequested!
    let pli = RtcpCompoundPacket::builder()
        .packet(RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Pli(
            RtcpPliPacket::new(0x1111_2222, engine.config.base_local_ssrc),
        )))
        .build_reduced()
        .unwrap();
    let pli_msg = RtspMessage::Interleaved(
        RtspInterleavedPacket::try_new(1, pli.encode_to_bytes().unwrap()).unwrap(),
    );
    engine.feed_inbound(t0, &encode_server_msg(pli_msg));
    let ev = engine.step(t0, &mut tap).unwrap();
    assert!(matches!(ev, Some(RtspClientEvent::KeyFrameRequested)));
}
