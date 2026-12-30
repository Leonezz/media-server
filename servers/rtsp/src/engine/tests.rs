use std::time::{Duration, SystemTime, UNIX_EPOCH};

use codec_common::{
    FrameType, MediaFrameTimestamp,
    video::{VideoCodecCommon, VideoFrameInfo, VideoFrameUnit},
};
use rtp_formats::{
    header::RtpHeaderBuilder,
    packet::RtpTrivialPacket,
    rtcp::{RtcpPacket, compound_packet::RtcpCompoundPacket},
};
use rtsp_formats::{consts::version::RtspVersion, interleaved::RtspInterleavedPacket};
use wire_codec::{WireDecode, WireEncode};

use super::*;

mod record_sync;

const VP8_ANNOUNCE_SDP: &str = "v=0\r\n\
o=- 0 0 IN IP4 127.0.0.1\r\n\
s=SansIoTest\r\n\
c=IN IP4 127.0.0.1\r\n\
t=0 0\r\n\
m=video 0 RTP/AVP 96\r\n\
b=AS:16\r\n\
a=rtpmap:96 VP8/90000\r\n\
a=control:streamid=0\r\n";

fn take_all_outbound_messages(engine: &mut RtspServerEngine) -> Vec<RtspMessage> {
    let mut buf = BytesMut::from(engine.out_buf());
    engine.on_outbound_written(Instant::now(), buf.len());
    let mut codec = RtspMessageFramed::default();
    let mut msgs = Vec::new();
    while let Some(m) = codec.decode(&mut buf).unwrap() {
        msgs.push(m);
    }
    assert!(buf.is_empty());
    msgs
}

fn encode_client_msg(msg: RtspMessage) -> BytesMut {
    let mut buf = BytesMut::new();
    RtspMessageFramed::default().encode(msg, &mut buf).unwrap();
    buf
}

#[test]
fn udp_setup_resolves_single_ports_only_for_rtsp_1_and_never_overwrites_a_pair() {
    let base = "rtsp://127.0.0.1/live/test";
    let mut engine = RtspServerEngine::new(ClockAnchor::now());
    engine
        .set_presentation(
            VP8_ANNOUNCE_SDP.parse().unwrap(),
            base.parse().unwrap(),
            RtspDirection::Play,
        )
        .unwrap();
    let setup = |version, value: &str| {
        RtspRequest::builder(
            RtspMethod::Setup,
            format!("{base}/streamid=0").parse::<url::Url>().unwrap(),
        )
        .version(version)
        .header(RtspHeader::CSeq, "1")
        .unwrap()
        .header(RtspHeader::Transport, format!("RTP/AVP;unicast;{value}"))
        .unwrap()
        .build()
        .unwrap()
    };
    for (version, value) in [
        (RtspVersion::V2, "client_port=5000"),
        (RtspVersion::V1, "client_port=5000-5000"),
        (RtspVersion::V1, "client_port=5000-5000;client_port=5000"),
    ] {
        assert!(matches!(
            engine.prepare_setup(&setup(version, value)),
            Err(crate::errors::RtspServerError::SetupRejected(
                RtspStatus::UnsupportedTransport
            ))
        ));
    }
    let plan = engine
        .prepare_setup(&setup(RtspVersion::V1, "client_port=5000"))
        .unwrap();
    assert_eq!(plan.client_ports(), Some((5000, 5001)));
}

#[test]
fn setup_and_aggregate_match_explicit_and_implicit_default_ports() {
    for (scheme, port) in [("rtsp", 554), ("rtsps", 322)] {
        let base = format!("{scheme}://cam/live/test");
        let explicit = format!("{scheme}://cam:{port}/live/test");
        let other = format!("{scheme}://cam:8554/live/test");
        let mut engine = RtspServerEngine::new(ClockAnchor::now());
        let sdp = VP8_ANNOUNCE_SDP.replace("streamid=0", &format!("{base}/streamid=0"));
        engine
            .set_presentation(
                sdp.parse().unwrap(),
                base.parse().unwrap(),
                RtspDirection::Record,
            )
            .unwrap();
        let setup = |url: &str| {
            RtspRequest::builder(
                RtspMethod::Setup,
                format!("{url}/streamid=0").parse::<url::Url>().unwrap(),
            )
            .version(RtspVersion::V1)
            .header(RtspHeader::CSeq, "1")
            .unwrap()
            .header(RtspHeader::Transport, "RTP/AVP/TCP;unicast;mode=record")
            .unwrap()
            .build()
            .unwrap()
        };
        assert!(engine.prepare_setup(&setup(&explicit)).is_ok());
        assert!(engine.matches_aggregate(&explicit.parse().unwrap()));
        assert!(engine.prepare_setup(&setup(&other)).is_err());
        assert!(!engine.matches_aggregate(&other.parse().unwrap()));
    }
}

#[test]
fn tcp_interleaved_publish_emits_frames_and_periodic_rtcp_rr_without_publisher_rtcp() {
    let t0 = Instant::now();
    let anchor = ClockAnchor::new(t0, UNIX_EPOCH + Duration::from_secs(1_750_000_000));
    let mut engine = RtspServerEngine::new(anchor);

    // 1. OPTIONS handled synchronously inside engine
    let options_req = RtspRequest::builder(
        RtspMethod::Options,
        "rtsp://127.0.0.1:8554/live/vp8"
            .parse::<url::Url>()
            .unwrap(),
    )
    .version(RtspVersion::V1)
    .header(RtspHeader::CSeq, "1")
    .unwrap()
    .build()
    .unwrap();
    engine.feed_inbound(&encode_client_msg(RtspMessage::Request(options_req)));
    assert!(engine.step(t0).unwrap().is_none());
    let msgs = take_all_outbound_messages(&mut engine);
    assert_eq!(msgs.len(), 1);
    match &msgs[0] {
        RtspMessage::Response(res) => assert_eq!(res.status(), RtspStatus::OK),
        other => panic!("expected OPTIONS 200 OK, got {other:?}"),
    }

    // 2. ANNOUNCE -> ControlRequest -> set_presentation + send_response
    let announce_req = RtspRequest::builder(
        RtspMethod::Announce,
        "rtsp://127.0.0.1:8554/live/vp8"
            .parse::<url::Url>()
            .unwrap(),
    )
    .version(RtspVersion::V1)
    .header(RtspHeader::CSeq, "2")
    .unwrap()
    .body(
        rtsp_formats::header::ContentType::Sdp,
        VP8_ANNOUNCE_SDP.to_owned(),
    )
    .build()
    .unwrap();
    engine.feed_inbound(&encode_client_msg(RtspMessage::Request(announce_req)));
    let Some(RtspEngineEvent::ControlRequest(req)) = engine.step(t0).unwrap() else {
        panic!("expected ControlRequest(ANNOUNCE)");
    };
    let parsed_sdp: Sdp = req.body_text().unwrap().unwrap().parse().unwrap();
    engine
        .set_presentation(
            parsed_sdp,
            req.uri().unwrap().clone(),
            RtspDirection::Record,
        )
        .unwrap();
    engine
        .send_response(&req, rtsp_server_simple_response(RtspStatus::OK))
        .unwrap();
    let _ = take_all_outbound_messages(&mut engine);

    // 3. SETUP (TCP Interleaved, mode=record)
    let setup_req = RtspRequest::builder(
        RtspMethod::Setup,
        "rtsp://127.0.0.1:8554/live/vp8/streamid=0"
            .parse::<url::Url>()
            .unwrap(),
    )
    .version(RtspVersion::V1)
    .header(RtspHeader::CSeq, "3")
    .unwrap()
    .header(RtspHeader::Transport, "RTP/AVP/TCP;unicast;mode=record")
    .unwrap()
    .build()
    .unwrap();
    engine.feed_inbound(&encode_client_msg(RtspMessage::Request(setup_req)));
    let Some(RtspEngineEvent::ControlRequest(req)) = engine.step(t0).unwrap() else {
        panic!("expected ControlRequest(SETUP)");
    };
    let plan = engine.prepare_setup(&req).expect("valid SETUP plan");
    assert!(plan.is_record && plan.is_tcp);
    let commit = plan
        .stage(t0, 0x7777_0001, "sess-1".to_owned(), None, 1.0)
        .unwrap()
        .commit();
    assert_eq!(commit.server_transport.interleaved, Some((0, 1)));
    engine.send_response(&req, commit.response).unwrap();
    let _ = take_all_outbound_messages(&mut engine);

    // 4. RECORD waits for publication and credential checks
    let record_req = RtspRequest::builder(
        RtspMethod::Record,
        "rtsp://127.0.0.1:8554/live/vp8"
            .parse::<url::Url>()
            .unwrap(),
    )
    .version(RtspVersion::V1)
    .header(RtspHeader::CSeq, "4")
    .unwrap()
    .header(RtspHeader::Session, "sess-1")
    .unwrap()
    .build()
    .unwrap();
    engine.feed_inbound(&encode_client_msg(RtspMessage::Request(record_req)));
    let Some(RtspEngineEvent::ControlRequest(request)) = engine.step(t0).unwrap() else {
        panic!("RECORD bypassed admission");
    };
    assert_eq!(engine.mode(), RtspEngineMode::PublishSetup);
    engine
        .send_response(&request, rtsp_server_simple_response(RtspStatus::OK))
        .unwrap();
    assert_eq!(engine.mode(), RtspEngineMode::Recording);
    assert_eq!(engine.idle_deadline, Some(t0 + SESSION_TIMEOUT));
    let _ = take_all_outbound_messages(&mut engine);

    // Dropped input must not refresh the recording lease or poison the next packet.
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);
    for _ in 0..7 {
        for channel in [0, 1, 99] {
            let msg = RtspMessage::Interleaved(
                RtspInterleavedPacket::try_new(channel, Bytes::from_static(b"PRIVATE")).unwrap(),
            );
            engine.feed_inbound(&encode_client_msg(msg));
            assert!(
                engine
                    .step(t0 + Duration::from_millis(10))
                    .unwrap()
                    .is_none()
            );
        }
    }
    assert_eq!(engine.idle_deadline, Some(t0 + SESSION_TIMEOUT));
    let output = logs.contents();
    assert_eq!(output.matches("rtp.decode").count(), 6, "{output}");
    assert_eq!(output.matches("rtcp=true").count(), 3, "{output}");
    assert_eq!(output.matches("rtcp=false").count(), 3, "{output}");
    assert_eq!(
        output.matches("rtsp.unknown_channel").count(),
        3,
        "{output}"
    );
    assert!(!output.contains("PRIVATE"));

    // 5. Feed an interleaved VP8 RTP keyframe (320x240) on channel 0
    //    [0x10 (S=1, PartID=0), 3B VP8 frame tag 0x10 0x00 0x00, 0x9D 0x01 0x2A, 320x240 LE]
    let vp8_rtp_payload = Bytes::from_static(&[
        0x10, 0x10, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xF0, 0x00, 0xAA,
    ]);
    let rtp_pkt = RtpTrivialPacket::new(
        RtpHeaderBuilder::new(96u8.try_into().unwrap())
            .marker(true)
            .sequence_number(1)
            .timestamp(90_000)
            .ssrc(0x9999_8888)
            .build(),
        vp8_rtp_payload,
    );
    let interleaved = RtspMessage::Interleaved(
        RtspInterleavedPacket::try_new(0, rtp_pkt.encode_to_bytes().unwrap()).unwrap(),
    );
    engine.feed_inbound(&encode_client_msg(interleaved));
    let Some(RtspEngineEvent::IngressMediaFrames(frames)) =
        engine.step(t0 + Duration::from_millis(33)).unwrap()
    else {
        panic!("expected IngressMediaFrames");
    };
    assert_eq!(frames.len(), 2);
    assert_eq!(
        engine.idle_deadline,
        Some(t0 + Duration::from_millis(33) + SESSION_TIMEOUT)
    );
    assert!(matches!(frames[0], MediaFrame::VideoConfig { .. }));
    assert!(matches!(frames[1], MediaFrame::Video { .. }));

    // 6. Advance virtual monotonic clock to `poll_timeout()` (t0 + 2500ms) ->
    //    engine MUST emit an interleaved RTCP Receiver Report (RR) on channel 1
    //    even though publisher sent ZERO RTCP packets!
    let deadline = engine.poll_timeout().expect("RTCP timer armed");
    assert_eq!(deadline, t0 + Duration::from_millis(2500));
    engine.handle_timeout(deadline, 1.0).unwrap();

    assert_eq!(
        engine.tracks[0]
            .rtp_engine
            .inspect_inbound(None, t0)
            .rr_tx_count,
        0
    );
    engine.request_publisher_keyframe(deadline, 1.0).unwrap();
    let partial = engine.pending_outbound_len() - 1;
    let prefix = engine.out_buf()[..partial].to_vec();
    engine.on_outbound_written(t0 + Duration::from_millis(2500), partial);
    assert_eq!(
        engine.tracks[0]
            .rtp_engine
            .inspect_inbound(None, t0)
            .rr_tx_count,
        0
    );
    let mut buf = BytesMut::from(prefix.as_slice());
    buf.extend_from_slice(engine.out_buf());
    engine.on_outbound_written(t0 + Duration::from_millis(2500), 1);
    assert_eq!(
        engine.tracks[0]
            .rtp_engine
            .inspect_inbound(None, t0)
            .rr_tx_count,
        1
    );
    engine.handle_timeout(deadline, 1.0).unwrap();
    let pending = take_all_outbound_messages(&mut engine);
    let [RtspMessage::Interleaved(feedback)] = pending.as_slice() else {
        panic!("queued PLI lost")
    };
    assert!(
        RtcpCompoundPacket::decode_exact(feedback.payload().as_ref())
            .unwrap()
            .packets()
            .iter()
            .any(|packet| matches!(packet, RtcpPacket::PayloadFeedback(_)))
    );
    let rtcp_msg = RtspMessageFramed::default()
        .decode(&mut buf)
        .unwrap()
        .unwrap();
    assert!(buf.is_empty());
    match &rtcp_msg {
        RtspMessage::Interleaved(pkt) => {
            assert_eq!(pkt.channel_id, 1);
            let compound = RtcpCompoundPacket::decode_exact(pkt.payload().as_ref()).unwrap();
            let rr = compound
                .packets()
                .iter()
                .find_map(|p| match p {
                    RtcpPacket::ReceiverReport(rr) => Some(rr),
                    _ => None,
                })
                .expect("expected RTCP ReceiverReport on channel 1");
            assert_eq!(rr.sender_ssrc, 0x7777_0001);
            assert_eq!(rr.report_blocks().len(), 1);
            assert_eq!(rr.report_blocks()[0].ssrc, 0x9999_8888);
        }
        other => panic!("expected Interleaved RTCP RR, got {other:?}"),
    }
}

fn udp_player(t0: Instant) -> RtspServerEngine {
    udp_player_track(t0, "video", "VP8/90000")
}

fn udp_player_track(t0: Instant, kind: &str, encoding: &str) -> RtspServerEngine {
    let anchor = ClockAnchor::new(t0, SystemTime::now());
    let mut engine = RtspServerEngine::new(anchor);
    let sdp: Sdp = format!(
        "v=0\r\no=- 0 0 IN IP4 0.0.0.0\r\ns=live/play\r\nt=0 0\r\na=control:*\r\n\
         m={kind} 0 RTP/AVP 96\r\na=rtpmap:96 {encoding}\r\na=control:control=track\r\n"
    )
    .parse()
    .unwrap();
    engine
        .set_presentation(
            sdp,
            "rtsp://127.0.0.1:8554/live/play".parse().unwrap(),
            RtspDirection::Play,
        )
        .unwrap();

    let setup_req = RtspRequest::builder(
        RtspMethod::Setup,
        "rtsp://127.0.0.1:8554/live/play/control=track"
            .parse::<url::Url>()
            .unwrap(),
    )
    .version(RtspVersion::V1)
    .header(RtspHeader::CSeq, "2")
    .unwrap()
    .header(
        RtspHeader::Transport,
        "RTP/AVP;unicast;client_port=50000-50001",
    )
    .unwrap()
    .build()
    .unwrap();
    let plan = engine.prepare_setup(&setup_req).unwrap();
    assert!(!plan.is_record && !plan.is_tcp);
    assert_eq!(plan.client_ports, Some((50000, 50001)));

    let commit = plan
        .stage(
            t0,
            0x1234_5678,
            "play-sess".to_owned(),
            Some((60000, 60001)),
            1.0,
        )
        .unwrap()
        .commit();
    assert_eq!(
        commit.server_transport.server_port,
        Some(rtsp_formats::header::transport::TransportPorts::Pair(
            60000, 60001
        ))
    );
    engine.feed_inbound(
        b"PLAY rtsp://127.0.0.1:8554/live/play RTSP/1.0\r\nCSeq: 3\r\nSession: play-sess\r\n\r\n",
    );
    let Some(RtspEngineEvent::ControlRequest(request)) = engine.step(t0).unwrap() else {
        panic!("missing PLAY");
    };
    engine.mark_playing(true);
    engine
        .send_response(&request, rtsp_server_simple_response(RtspStatus::OK))
        .unwrap();
    take_all_outbound_messages(&mut engine);
    assert_eq!(engine.idle_deadline, Some(t0 + SESSION_TIMEOUT));
    engine
}

fn peer_feedback(packet: rtp_formats::rtcp::feedback::RtcpFeedbackPacket) -> Bytes {
    use rtp_formats::rtcp::{
        receiver_report::RtcpReceiverReport, sdes::RtcpSourceDescriptionPacket,
    };
    RtcpCompoundPacket::builder()
        .packet(RtcpPacket::ReceiverReport(
            RtcpReceiverReport::builder().ssrc(1).build(),
        ))
        .packet(RtcpPacket::SourceDescription(
            RtcpSourceDescriptionPacket::builder()
                .cname(1, "peer".into())
                .unwrap()
                .build()
                .unwrap(),
        ))
        .packet(RtcpPacket::PayloadFeedback(packet))
        .build()
        .unwrap()
        .encode_to_bytes()
        .unwrap()
}

#[test]
fn playback_honors_keyframe_feedback_only_for_its_video_sender() {
    use rtp_formats::rtcp::feedback::{FirEntry, RtcpFeedbackPacket, RtcpFirPacket, RtcpPliPacket};
    let now = Instant::now();
    for (kind, encoding) in [("video", "VP8/90000"), ("audio", "opus/48000/2")] {
        let mut engine = udp_player_track(now, kind, encoding);
        let local = engine.tracks[0].rtp_engine.local_ssrc();
        let other = local.wrapping_add(1);
        let pli = |ssrc| RtcpFeedbackPacket::Pli(RtcpPliPacket::new(1, ssrc));
        let fir = |targets: &[u32]| {
            RtcpFeedbackPacket::Fir(RtcpFirPacket::new(
                1,
                0,
                targets
                    .iter()
                    .map(|&ssrc| FirEntry { ssrc, seq_nr: 1 })
                    .collect(),
            ))
        };
        for (packet, targeted) in [
            (pli(other), false),
            (fir(&[other]), false),
            (pli(local), true),
            (fir(&[other, local]), true),
        ] {
            let event = engine
                .handle_udp_datagram(now, 0, true, &peer_feedback(packet))
                .unwrap();
            if targeted && kind == "video" {
                assert!(matches!(event, Some(RtspEngineEvent::KeyFrameRequested)));
            } else {
                assert!(event.is_none(), "{kind} targeted={targeted}");
            }
            assert!(
                engine.step(now).unwrap().is_none(),
                "{kind} targeted={targeted}"
            );
        }
    }
}

#[test]
fn only_valid_peer_rtcp_renews_udp_playback() {
    use rtp_formats::rtcp::feedback::{RtcpFeedbackPacket, RtcpPliPacket};
    let now = Instant::now();
    let mut engine = udp_player(now);
    let bare_pli = RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Pli(RtcpPliPacket::new(1, 2)))
        .encode_to_bytes()
        .unwrap();
    let valid_rtcp = peer_feedback(RtcpFeedbackPacket::Pli(RtcpPliPacket::new(1, 2)));
    let late = now + Duration::from_secs(59);
    engine.handle_timeout(late, 1.0).unwrap();
    engine
        .handle_udp_datagram(late, 0, true, b"invalid")
        .unwrap();
    // RTP/AVP requires compound RTCP; a bare PLI does not renew playback.
    engine
        .handle_udp_datagram(late, 0, true, &bare_pli)
        .unwrap();
    engine
        .handle_udp_datagram(late, 5, true, &valid_rtcp)
        .unwrap();
    assert_eq!(engine.poll_timeout(), Some(now + SESSION_TIMEOUT));
    engine
        .handle_udp_datagram(late, 0, true, &valid_rtcp)
        .unwrap();
    assert_eq!(engine.poll_timeout(), Some(late + SESSION_TIMEOUT));
    engine.handle_timeout(now + SESSION_TIMEOUT, 1.0).unwrap();
    let due = late + SESSION_TIMEOUT;
    engine
        .handle_udp_datagram(due, 0, true, &valid_rtcp)
        .unwrap();
    assert!(matches!(engine.handle_timeout(due, 1.0),
        Err(crate::errors::RtspServerError::IoError(e)) if e.kind() == std::io::ErrorKind::TimedOut));
    engine.reset_presentation();
    assert!(engine.poll_timeout().is_none());
}

#[test]
fn pipelined_options_yield_without_needing_another_read() {
    let mut engine = RtspServerEngine::new(ClockAnchor::now());
    for cseq in 1..=33 {
        engine.feed_inbound(
            format!("OPTIONS rtsp://localhost/live/play RTSP/1.0\r\nCSeq: {cseq}\r\n\r\n")
                .as_bytes(),
        );
    }
    assert!(engine.step(Instant::now()).unwrap().is_none());
    assert!(engine.needs_step());
    assert_eq!(take_all_outbound_messages(&mut engine).len(), 32);
    assert!(engine.step(Instant::now()).unwrap().is_none());
    assert!(!engine.needs_step());
    assert_eq!(take_all_outbound_messages(&mut engine).len(), 1);
}

#[test]
fn large_udp_sample_yields_between_batches_and_reset_discards_the_cursor() {
    let now = Instant::now();
    let mut engine = udp_player(now);
    let mut data = vec![0u8; 128 * 1024];
    data[..10].copy_from_slice(&[0x10, 0, 0, 0x9d, 1, 0x2a, 0x40, 1, 0xf0, 0]);
    let frame = MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::VP8,
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_ms(33),
        ),
        payload: VideoFrameUnit::Vp8 {
            frame: Bytes::from(data),
        },
    };
    engine.push_egress_frame(now, frame.clone()).unwrap();
    let mut turns = 0;
    let mut last: Option<u16> = None;
    loop {
        turns += 1;
        let mut count = 0;
        while let Some(packet) = engine.pop_outbound_udp() {
            let seq = u16::from_be_bytes([packet.payload[2], packet.payload[3]]);
            if let Some(prev) = last {
                assert_eq!(seq, prev.wrapping_add(1));
            }
            last = Some(seq);
            let n = packet.payload.len();
            engine.finish_udp(now, packet, crate::engine::RtspUdpSendOutcome::Sent(n));
            count += 1;
        }
        assert!((1..=32).contains(&count));
        if !engine.has_pending_sample() {
            break;
        }
        engine.resume_egress(now).unwrap();
    }
    assert!(turns > 1);
    engine.push_egress_frame(now, frame).unwrap();
    assert!(engine.has_pending_sample());
    engine.reset_presentation();
    assert!(!engine.has_pending_sample());
    assert!(!engine.has_pending_udp());
}

#[test]
fn udp_play_egress_emits_rtp_and_periodic_rtcp_sr_datagrams() {
    let t0 = Instant::now();
    let mut engine = udp_player(t0);

    // Non-keyframe before first keyframe must be gated
    let inter = MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::VP8,
            FrameType::CodedFrames,
            MediaFrameTimestamp::with_timestamp_ms(0),
        ),
        payload: VideoFrameUnit::Vp8 {
            frame: Bytes::from_static(&[0x11, 0x00, 0x00, 0xAA]),
        },
    };
    engine.push_egress_frame(t0, inter).unwrap();
    assert!(engine.pop_outbound_udp().is_none());

    // First keyframe is packetized and queued on UDP RTP channel
    let kf = MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::VP8,
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_ms(33),
        ),
        payload: VideoFrameUnit::Vp8 {
            frame: Bytes::from_static(&[
                0x10, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xF0, 0x00,
            ]),
        },
    };
    engine
        .push_egress_frame(t0 + Duration::from_millis(31), kf.clone())
        .unwrap();
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);
    let failed = engine.pop_outbound_udp().unwrap();
    engine.finish_udp(
        t0 + Duration::from_millis(32),
        failed,
        crate::engine::RtspUdpSendOutcome::Sent(1),
    );
    assert_eq!(
        engine.tracks[0].rtp_engine.inspect_outbound(t0).packets_tx,
        0
    );
    engine
        .push_egress_frame(t0 + Duration::from_millis(33), kf)
        .unwrap();
    let dgram = engine.pop_outbound_udp().expect("UDP RTP datagram emitted");
    assert_eq!(dgram.track_index, 0);
    assert!(!dgram.is_rtcp);
    assert_eq!(
        engine.tracks[0].rtp_engine.inspect_outbound(t0).packets_tx,
        0
    );
    let sent = dgram.payload.len();
    engine.finish_udp(
        t0 + Duration::from_millis(33),
        dgram,
        crate::engine::RtspUdpSendOutcome::Sent(sent),
    );
    assert_eq!(
        engine.tracks[0]
            .rtp_engine
            .inspect_outbound(t0 + Duration::from_millis(34))
            .packets_tx,
        1
    );

    // At t0 + 2500ms, periodic RTCP Sender Report (SR) is queued on UDP RTCP channel!
    engine
        .handle_timeout(t0 + Duration::from_millis(2500), 1.0)
        .unwrap();
    let rtcp_dgram = engine
        .pop_outbound_udp()
        .expect("UDP RTCP SR datagram emitted");
    assert_eq!(rtcp_dgram.track_index, 0);
    assert!(rtcp_dgram.is_rtcp);
    let compound = RtcpCompoundPacket::decode_exact(&rtcp_dgram.payload[..]).unwrap();
    assert!(
        compound
            .packets()
            .iter()
            .any(|p| matches!(p, RtcpPacket::SenderReport(_)))
    );
    let now = t0 + Duration::from_millis(2500);
    assert_eq!(
        engine.poll_timeout(),
        Some(t0 + SESSION_TIMEOUT),
        "sending media and reports must not postpone peer inactivity"
    );
    engine.finish_udp(
        now,
        rtcp_dgram,
        crate::engine::RtspUdpSendOutcome::QueueExpired,
    );
    assert_eq!(
        engine.tracks[0]
            .rtp_engine
            .inspect_outbound(now)
            .sr_tx_count,
        0
    );
    let retry = engine.poll_timeout().unwrap();
    assert!(retry > now);
    engine.handle_timeout(retry, 1.0).unwrap();
    let report = engine.pop_outbound_udp().unwrap();
    let bytes = report.payload.len();
    engine.finish_udp(
        retry,
        report,
        crate::engine::RtspUdpSendOutcome::Sent(bytes),
    );
    let output = logs.contents();
    assert_eq!(output.matches("rtsp.udp_send").count(), 2, "{output}");
    assert!(output.contains("rtsp.udp_short"), "{output}");
    assert!(output.contains("media_type=\"video\""), "{output}");
    assert!(output.contains("written=1"), "{output}");
    assert!(output.contains("rtcp=true"), "{output}");
    assert_eq!(engine.tracks[0].udp_drop_samplers.total(), 2);
    assert_eq!(
        engine.tracks[0]
            .rtp_engine
            .inspect_outbound(retry)
            .sr_tx_count,
        1
    );
}

#[test]
fn expired_udp_rtp_packet_is_correlated_without_double_counting_or_stopping_delivery() {
    use crate::obs::{RtspTrackDirectionSnapshot, RtspUdpDropReason};

    let t0 = Instant::now();
    let obs_hub = observability::ObservabilityHub::with_defaults();
    let session_obs = crate::obs::RtspSessionObs::register_with_id(
        &obs_hub,
        "obs-sess-153".into(),
        "127.0.0.1:50000".parse().unwrap(),
    );
    let mut engine = udp_player(t0);
    engine.obs_session_id = Some(session_obs.session_id().to_owned());
    engine.session_id = Some("rtsp-hdr-153".into());
    session_obs.attach_track(
        std::sync::Arc::clone(engine.tracks[0].observer()),
        &rtsp_formats::header::transport::TransportHeader::default(),
    );
    let kf = MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::VP8,
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_ms(40),
        ),
        payload: VideoFrameUnit::Vp8 {
            frame: Bytes::from_static(&[
                0x10, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xF0, 0x00,
            ]),
        },
    };
    engine.push_egress_frame(t0, kf.clone()).unwrap();
    let dropped = engine.pop_outbound_udp().unwrap();
    let expected_seq = u16::from_be_bytes([dropped.payload[2], dropped.payload[3]]);
    let expected_ts = u32::from_be_bytes(dropped.payload[4..8].try_into().unwrap());
    let expected_ssrc = u32::from_be_bytes(dropped.payload[8..12].try_into().unwrap());
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);

    let expire_at = t0 + Duration::from_millis(260);
    engine.finish_udp(
        expire_at,
        dropped,
        crate::engine::RtspUdpSendOutcome::QueueExpired,
    );
    assert_eq!(
        engine.tracks[0]
            .rtp_engine
            .inspect_outbound(expire_at)
            .packets_tx,
        0
    );

    let RtspTrackDirectionSnapshot::Play { udp_drops, .. } =
        engine.tracks[0].track_obs.inspect(expire_at).media
    else {
        unreachable!();
    };
    let stats = udp_drops.expect("drop stats recorded");
    assert_eq!(stats.queue_expired, 1);
    assert_eq!(stats.send_timeout, 0);
    assert_eq!(stats.short, 0);
    assert_eq!(stats.failed, 0);
    let last = stats.last_drop.expect("last_drop populated");
    assert_eq!(last.reason, RtspUdpDropReason::QueueExpired);
    assert_eq!(last.track_index, 0);
    assert!(!last.is_rtcp);
    assert_eq!(last.ssrc, Some(expected_ssrc));
    assert_eq!(last.sequence_number, Some(expected_seq));
    assert_eq!(last.rtp_timestamp, Some(expected_ts));
    assert_eq!(last.queue_age_ms, 260);
    assert_eq!(last.queue_depth, 1);
    assert_eq!(last.enqueued_depth, 1);

    let text = logs.contents();
    assert!(text.contains("session_id=\"obs-sess-153\""), "{text}");
    assert!(text.contains("rtsp_session_id=\"rtsp-hdr-153\""), "{text}");
    assert!(text.contains("media_type=\"video\""), "{text}");
    assert!(text.contains("rtsp.udp_queue_expired"), "{text}");
    assert!(text.contains(&format!("seq={expected_seq}")), "{text}");
    assert!(text.contains(&format!("ssrc={expected_ssrc}")), "{text}");
    assert!(text.contains("queue_age_ms=260"), "{text}");

    // A second QueueExpired drop brings QueueExpired count to 2; the third drop overall
    // is the FIRST SendTimedOut and must still be sampled (not suppressed by QueueExpired).
    let second_time = t0 + Duration::from_millis(280);
    engine.push_egress_frame(second_time, kf.clone()).unwrap();
    let dropped_2 = engine.pop_outbound_udp().unwrap();
    engine.finish_udp(
        second_time + Duration::from_millis(255),
        dropped_2,
        crate::engine::RtspUdpSendOutcome::QueueExpired,
    );

    let next_time = t0 + Duration::from_millis(600);
    engine.push_egress_frame(next_time, kf.clone()).unwrap();
    let timed_out_dgram = engine.pop_outbound_udp().unwrap();
    engine.finish_udp(
        next_time + Duration::from_millis(251),
        timed_out_dgram,
        crate::engine::RtspUdpSendOutcome::SendTimedOut,
    );
    let RtspTrackDirectionSnapshot::Play { udp_drops, .. } = engine.tracks[0]
        .track_obs
        .inspect(next_time + Duration::from_millis(251))
        .media
    else {
        unreachable!();
    };
    let stats = udp_drops.unwrap();
    assert_eq!(stats.queue_expired, 2);
    assert_eq!(stats.send_timeout, 1);
    assert_eq!(
        stats.last_drop.unwrap().reason,
        RtspUdpDropReason::SendTimeout
    );
    assert!(
        logs.contents().contains("rtsp.udp_send_timeout"),
        "first SendTimedOut must not be suppressed by prior QueueExpired drops: {}",
        logs.contents()
    );

    // Multi-packet batch burst reports remaining queue depth at pop time on the head packet,
    // and RTCP push_front records enqueued_depth=1 with null (not 0) RTP header fields in events.
    let mut big_vp8 = vec![0u8; 4096];
    big_vp8[..10].copy_from_slice(&[0x10, 0, 0, 0x9d, 1, 0x2a, 0x40, 1, 0xf0, 0]);
    let big_kf = MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::VP8,
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_ms(80),
        ),
        payload: VideoFrameUnit::Vp8 {
            frame: Bytes::from(big_vp8),
        },
    };
    let burst_t = t0 + Duration::from_millis(900);
    engine.push_egress_frame(burst_t, big_kf).unwrap();
    let expected_burst_len = engine.udp_out.len();
    assert!(expected_burst_len >= 3);
    engine
        .handle_timeout(burst_t + Duration::from_millis(2500), 1.0)
        .unwrap();
    let rtcp_head = engine.pop_outbound_udp().unwrap();
    assert!(rtcp_head.is_rtcp);
    engine.finish_udp(
        burst_t + Duration::from_millis(2760),
        rtcp_head,
        crate::engine::RtspUdpSendOutcome::Io(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            "icmp",
        )),
    );
    let head_rtp = engine.pop_outbound_udp().unwrap();
    engine.finish_udp(
        burst_t + Duration::from_millis(2760),
        head_rtp,
        crate::engine::RtspUdpSendOutcome::QueueExpired,
    );
    let RtspTrackDirectionSnapshot::Play { udp_drops, .. } = engine.tracks[0]
        .track_obs
        .inspect(burst_t + Duration::from_millis(2760))
        .media
    else {
        unreachable!();
    };
    let head_drop = udp_drops.unwrap().last_drop.unwrap();
    assert_eq!(head_drop.queue_depth, expected_burst_len);
    assert_eq!(head_drop.enqueued_depth, 1);
    while let Some(rem) = engine.pop_outbound_udp() {
        let len = rem.payload.len();
        engine.finish_udp(burst_t, rem, crate::engine::RtspUdpSendOutcome::Sent(len));
    }

    let events = obs_hub
        .read_events(&observability::EventQuery {
            domain: Some("rtsp".to_owned()),
            ..Default::default()
        })
        .events;
    let rtcp_ev = events
        .iter()
        .find(|ev| ev.kind == "rtsp.udp_dropped" && ev.fields["is_rtcp"] == true)
        .expect("RTCP drop event emitted");
    assert_eq!(rtcp_ev.fields["media_type"], "video");
    assert_eq!(rtcp_ev.fields["enqueued_depth"], 1);
    assert_eq!(rtcp_ev.fields["count"], 1);
    assert!(rtcp_ev.fields["seq"].is_null(), "{rtcp_ev:?}");
    assert!(rtcp_ev.fields["ssrc"].is_null(), "{rtcp_ev:?}");
    assert!(rtcp_ev.fields["rtp_ts"].is_null(), "{rtcp_ev:?}");

    engine.push_egress_frame(next_time, kf).unwrap();
    let ok_dgram = engine.pop_outbound_udp().unwrap();
    let ok_len = ok_dgram.payload.len();
    engine.finish_udp(
        next_time,
        ok_dgram,
        crate::engine::RtspUdpSendOutcome::Sent(ok_len),
    );
    assert!(
        engine.tracks[0]
            .rtp_engine
            .inspect_outbound(next_time)
            .packets_tx
            >= 1
    );
    engine.feed_inbound(
        b"GET_PARAMETER rtsp://127.0.0.1/live/test RTSP/1.0\r\nCSeq: 2\r\nSession: rtsp-hdr-153\r\n\r\n",
    );
    assert!(engine.step(next_time).unwrap().is_none());
    let resp = std::str::from_utf8(engine.out_buf()).unwrap();
    assert!(
        resp.contains("200 OK") && resp.contains("CSeq: 2"),
        "{resp}"
    );
}

#[test]
fn cleartext_rtsp_rejects_savp_and_crypto_attributes_and_describe_uses_single_suite() {
    let mut engine = RtspServerEngine::new(ClockAnchor::now());
    let savp_sdp: Sdp = VP8_ANNOUNCE_SDP
        .replace("RTP/AVP", "RTP/SAVPF")
        .parse()
        .unwrap();
    let err = engine
        .set_presentation(
            savp_sdp,
            "rtsp://127.0.0.1:8554/live/s".parse().unwrap(),
            RtspDirection::Record,
        )
        .unwrap_err();
    assert_eq!(err.status(), RtspStatus::UnsupportedTransport);

    let crypto_attr = sdp_formats::attributes::crypto::SdpCryptoAttribute::new(
        1,
        "AEAD_AES_128_GCM",
        vec![7u8; 28],
    );
    let crypto_sdp: Sdp = format!("{VP8_ANNOUNCE_SDP}a=crypto:{crypto_attr}\r\n")
        .parse()
        .unwrap();
    let err = engine
        .set_presentation(
            crypto_sdp,
            "rtsp://127.0.0.1:8554/live/s".parse().unwrap(),
            RtspDirection::Record,
        )
        .unwrap_err();
    assert_eq!(err.status(), RtspStatus::UnsupportedTransport);

    // DESCRIBE advertises exactly one deterministic crypto suite matching SETUP.
    let sdp = rtsp_formats::sdp_extension::presentation_sdp("live/s".into())
        .media_description(setup::attach_sdes_crypto_offers(
            rtp_adapter::sdp::RtpMediaParameters::from_video_config(
                &codec_common::video::VideoConfig::Vp8(
                    codec_common::video::Vp8VideoConfig::default(),
                ),
            )
            .unwrap()
            .into_rtp_avp_media(),
        ))
        .build()
        .unwrap();
    let cryptos: Vec<_> = sdp.media_description[0]
        .attributes
        .iter()
        .filter_map(|a| match a {
            sdp_formats::attributes::SDPAttribute::Crypto(c) => Some(c),
            _ => None,
        })
        .collect();
    assert_eq!(cryptos.len(), 1);
    assert_eq!(cryptos[0].suite, "AEAD_AES_128_GCM");
}

#[test]
fn srtp_error_source_preserved_and_output_budget_checked_before_protect() {
    let mut engine = RtspServerEngine::new(ClockAnchor::now());
    engine.set_tls_control(true);
    let crypto_attr = sdp_formats::attributes::crypto::SdpCryptoAttribute::new(
        1,
        "AEAD_AES_128_GCM",
        vec![0x55; 28],
    );
    let sdp: Sdp = format!("{VP8_ANNOUNCE_SDP}a=crypto:{crypto_attr}\r\n")
        .parse()
        .unwrap();
    engine
        .set_presentation(
            sdp,
            "rtsps://127.0.0.1:322/live/bad".parse().unwrap(),
            RtspDirection::Record,
        )
        .unwrap();
    let req = RtspRequest::builder(
        RtspMethod::Setup,
        "rtsps://127.0.0.1:322/live/bad/streamid=0"
            .parse::<url::Url>()
            .unwrap(),
    )
    .version(RtspVersion::V1)
    .header(RtspHeader::CSeq, "1")
    .unwrap()
    .header(
        RtspHeader::Transport,
        "RTP/SAVPF/TCP;unicast;interleaved=0-1;mode=record",
    )
    .unwrap()
    .build()
    .unwrap();
    let mut plan = engine.prepare_setup(&req).unwrap();
    // Corrupt staged key material to verify stage() preserves SrtpError as source.
    plan.srtp = Some((rtp_session::srtp::SrtpProfile::AeadAes128Gcm, vec![1; 4]));
    let err = plan
        .stage(Instant::now(), 0x1122_3344, "sid".into(), None, 1.0)
        .err()
        .expect("invalid SRTP key length must fail");
    assert!(matches!(err, crate::errors::RtspServerError::Srtp(_)));
    assert!(yams_diagnostics::find_source::<rtp_session::srtp::SrtpError>(&err).is_some());
}

#[test]
fn srtp_enqueue_checks_encrypted_budget_before_mutating_srtcp_index() {
    let t0 = Instant::now();
    let mut engine = RtspServerEngine::new(ClockAnchor::new(t0, UNIX_EPOCH));
    engine.set_tls_control(true);
    let key = [0x33u8; 28];
    let crypto_attr = sdp_formats::attributes::crypto::SdpCryptoAttribute::new(
        1,
        "AEAD_AES_128_GCM",
        key.to_vec(),
    );
    let sdp: Sdp = format!("{VP8_ANNOUNCE_SDP}a=crypto:{crypto_attr}\r\n")
        .parse()
        .unwrap();
    engine
        .set_presentation(
            sdp,
            "rtsps://127.0.0.1:322/live/budget".parse().unwrap(),
            RtspDirection::Record,
        )
        .unwrap();
    let req = RtspRequest::builder(
        RtspMethod::Setup,
        "rtsps://127.0.0.1:322/live/budget/streamid=0"
            .parse::<url::Url>()
            .unwrap(),
    )
    .version(RtspVersion::V1)
    .header(RtspHeader::CSeq, "1")
    .unwrap()
    .header(
        RtspHeader::Transport,
        "RTP/SAVPF/TCP;unicast;interleaved=0-1;mode=record",
    )
    .unwrap()
    .build()
    .unwrap();
    let plan = engine.prepare_setup(&req).unwrap();
    let _ = plan
        .stage(t0, 0x1122_3344, "sid".into(), None, 1.0)
        .unwrap()
        .commit();

    // Fill out_buf so an RTP packet fails OutputLimit BEFORE SRTP encryption runs.
    engine.out_buf.resize(8 * 1024 * 1024 - 128 * 1024 - 20, 0);
    let pkt = RtpTrivialPacket::new(
        RtpHeaderBuilder::new(96u8.try_into().unwrap())
            .sequence_number(1)
            .ssrc(0x1122_3344)
            .build(),
        Bytes::from_static(&[1, 2, 3, 4]),
    );
    let raw = pkt.encode_to_bytes().unwrap();
    let err = engine
        .enqueue_track_packet(0, t0, raw, egress::Completion::Retransmit(pkt))
        .unwrap_err();
    assert!(matches!(err, crate::errors::RtspServerError::OutputLimit));
    // First encrypted packet must still succeed with roc=0, seq=1 (no prior state advance).
    engine.out_buf.clear();
    let srtp_pair = rtp_session::srtp::SrtpContextPair::from_sdes_master(
        rtp_session::srtp::SrtpProfile::AeadAes128Gcm,
        &key,
    )
    .unwrap();
    let mut verifier = srtp_pair.inbound;
    let pkt2 = RtpTrivialPacket::new(
        RtpHeaderBuilder::new(96u8.try_into().unwrap())
            .sequence_number(1)
            .ssrc(0x1122_3344)
            .build(),
        Bytes::from_static(&[1, 2, 3, 4]),
    );
    let raw2 = pkt2.encode_to_bytes().unwrap();
    engine
        .enqueue_track_packet(0, t0, raw2.clone(), egress::Completion::Retransmit(pkt2))
        .unwrap();
    let mut wire = BytesMut::from(engine.out_buf());
    let Some(RtspMessage::Interleaved(il)) =
        RtspMessageFramed::default().decode(&mut wire).unwrap()
    else {
        panic!("expected interleaved SRTP packet");
    };
    assert_eq!(verifier.unprotect_rtp(il.payload()).unwrap(), raw2.as_ref());
}

#[test]
fn egress_dtmf_waits_behind_pending_sample_and_respects_queue_capacity() {
    use codec_common::audio::{
        AudioCodecCommon, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate,
    };
    use stream_center::gop::MediaFrame;
    use tokio_util::bytes::Bytes;

    let sdp = "v=0\r\n\
o=- 0 0 IN IP4 127.0.0.1\r\n\
s=DtmfOrderTest\r\n\
c=IN IP4 127.0.0.1\r\n\
t=0 0\r\n\
m=audio 0 RTP/AVP 0 101\r\n\
a=rtpmap:0 PCMU/8000/1\r\n\
a=rtpmap:101 telephone-event/8000\r\n\
a=fmtp:101 0-16\r\n\
a=control:streamid=0\r\n";

    let mut engine = RtspServerEngine::new(ClockAnchor::now());
    engine
        .set_presentation(
            sdp.parse().unwrap(),
            "rtsp://127.0.0.1/live/dtmf".parse().unwrap(),
            RtspDirection::Play,
        )
        .unwrap();
    let setup_req = RtspRequest::builder(
        RtspMethod::Setup,
        "rtsp://127.0.0.1/live/dtmf/streamid=0"
            .parse::<url::Url>()
            .unwrap(),
    )
    .version(RtspVersion::V1)
    .header(RtspHeader::CSeq, "1")
    .unwrap()
    .header(RtspHeader::Transport, "RTP/AVP/TCP;unicast;interleaved=0-1")
    .unwrap()
    .build()
    .unwrap();
    let now = Instant::now();
    let _ = engine
        .prepare_setup(&setup_req)
        .unwrap()
        .stage(now, 0x1234, "dtmf-sess".to_owned(), None, 1.0)
        .unwrap()
        .commit();
    engine.mark_playing(false);

    // Queue a multi-batch PCMU sample (1400 MTU => >32 packets for 64 KiB of PCMU audio).
    let big_audio = MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::G711MULawLogarithmicPCM,
            FrameType::CodedFrames,
            SampleRate::Hz8000,
            SampleFormat::U8,
            ChannelLayout::Mono,
            0,
        ),
        payload: Bytes::from(vec![0xFFu8; 64 * 1024]),
    };
    engine.push_egress_frame(now, big_audio).unwrap();
    assert!(
        engine.has_pending_sample(),
        "audio sample must span multiple batches"
    );

    // The burst is larger than the whole output queue, and is ordered behind audio.
    const LONG_TONE: u32 = 90 * 8_000;
    let dtmf = MediaFrame::Metadata {
        timestamp_nano: 80_000_000,
        metadata: Box::new(stream_center::metadata::StreamMetadata {
            dtmf: Some(stream_center::metadata::DtmfEventInfo {
                event: 5,
                volume_dbm0: 10,
                duration_ticks: LONG_TONE,
                clock_rate: 8_000,
                end: true,
            }),
            ..Default::default()
        }),
    };
    engine.push_egress_frame(now, dtmf).unwrap();

    // Drain everything over TCP completions and verify strictly monotonic sequence numbers
    // with ALL audio packets (PT=0) emitted before ANY DTMF packet (PT=101).
    let mut seqs_and_pts = Vec::new();
    let mut first_timestamp = None;
    let mut tones = rtp_formats::codec::telephone_event::RtpDtmfSequencer::new(8_000);
    let mut rounds = 0;
    let mut codec = RtspMessageFramed::default();
    loop {
        let mut buf = BytesMut::from(engine.out_buf());
        if !buf.is_empty() {
            engine.on_outbound_written(now, buf.len());
            while let Some(msg) = codec.decode(&mut buf).unwrap() {
                if let RtspMessage::Interleaved(ilv) = msg
                    && ilv.channel_id == 0
                {
                    let pkt = RtpTrivialPacket::decode_exact(ilv.payload().clone()).unwrap();
                    first_timestamp.get_or_insert(pkt.header.timestamp);
                    if pkt.header.payload_type() == 101 {
                        tones.push(&pkt).unwrap();
                    }
                    seqs_and_pts.push((pkt.header.sequence_number, pkt.header.payload_type()));
                }
            }
            assert!(buf.is_empty());
        }
        if !engine.has_pending_sample() {
            break;
        }
        assert!(engine.can_resume_egress());
        engine.resume_egress(now).unwrap();
        // The next batch is queued but not acknowledged. Neither offset PCM
        // packets nor continuation segments of the tone may rebase the SR.
        let report = engine.tracks[0]
            .rtp_engine
            .prepare_report(now + Duration::from_millis(125), 1.0, Vec::new())
            .unwrap();
        let RtcpPacket::SenderReport(sr) = &report.packet.packets()[0] else {
            panic!("expected a sender report after the first accepted write");
        };
        assert_eq!(
            sr.sender_info.sender_packet_count as usize,
            seqs_and_pts.len()
        );
        assert_eq!(
            sr.sender_info
                .rtp_timestamp
                .wrapping_sub(first_timestamp.unwrap()),
            1000
        );
        rounds += 1;
        assert!(rounds < 200, "resuming a tone must always make progress");
    }
    let event = tones.pop_event().unwrap();
    assert_eq!(event.duration_ticks, LONG_TONE);
    assert!(event.end);
    assert!(tones.pop_event().is_none());
    let first_dtmf = seqs_and_pts
        .iter()
        .position(|(_, pt)| *pt == 101)
        .expect("DTMF packets emitted");
    assert!(
        first_dtmf > 32,
        "DTMF must wait until all audio batches finish"
    );
    let tone_packets = seqs_and_pts.len() - first_dtmf;
    assert!(tone_packets > 4096);
    assert_eq!(rounds, tone_packets.div_ceil(32));
    assert!(seqs_and_pts[..first_dtmf].iter().all(|(_, pt)| *pt == 0));
    assert!(seqs_and_pts[first_dtmf..].iter().all(|(_, pt)| *pt == 101));
    for pair in seqs_and_pts.windows(2) {
        assert_eq!(
            pair[1].0,
            pair[0].0.wrapping_add(1),
            "sequence must remain strictly contiguous"
        );
    }

    // Saturate queue past can_buffer_batch() (512 KiB) and verify DTMF does NOT mutate
    // next_sequence or tear down the session.
    let next_seq_before = seqs_and_pts.last().unwrap().0.wrapping_add(1);
    engine.out_buf.extend(std::iter::repeat_n(0u8, 520 * 1024));
    assert!(!engine.can_buffer_batch());
    let dtmf2 = MediaFrame::Metadata {
        timestamp_nano: 160_000_000,
        metadata: Box::new(stream_center::metadata::StreamMetadata {
            dtmf: Some(stream_center::metadata::DtmfEventInfo {
                event: 9,
                volume_dbm0: 10,
                duration_ticks: 160,
                clock_rate: 8_000,
                end: true,
            }),
            ..Default::default()
        }),
    };
    engine.push_egress_frame(now, dtmf2).unwrap();
    assert!(engine.has_pending_sample());
    assert!(!engine.can_resume_egress());
    engine.out_buf.clear();
    assert!(engine.can_resume_egress());
    engine.resume_egress(now).unwrap();
    let mut after = BytesMut::from(engine.out_buf());
    engine.on_outbound_written(now, after.len());
    let first_after = match codec.decode(&mut after).unwrap().unwrap() {
        RtspMessage::Interleaved(ilv) => {
            RtpTrivialPacket::decode_exact(ilv.payload().clone()).unwrap()
        }
        other => panic!("expected interleaved packet, got {other:?}"),
    };
    assert_eq!(first_after.header.payload_type(), 101);
    assert_eq!(first_after.header.sequence_number, next_seq_before);
}

#[test]
fn rtsps_rejects_multicast_setup_across_all_profiles() {
    let mut engine = RtspServerEngine::new(ClockAnchor::now());
    engine.set_tls_control(true);
    let crypto_attr = sdp_formats::attributes::crypto::SdpCryptoAttribute::new(
        1,
        "AEAD_AES_128_GCM",
        vec![0x42; 28],
    );
    let sdp: Sdp = format!("{VP8_ANNOUNCE_SDP}a=crypto:{crypto_attr}\r\n")
        .replace("RTP/AVP", "RTP/SAVPF")
        .parse()
        .unwrap();
    engine
        .set_presentation(
            sdp,
            "rtsps://127.0.0.1:322/live/mcast".parse().unwrap(),
            RtspDirection::Play,
        )
        .unwrap();
    for transport in [
        "RTP/AVP;multicast",
        "RTP/AVP/UDP;multicast",
        "RTP/AVPF;multicast",
        "RTP/SAVP;multicast",
        "RTP/SAVPF;multicast",
    ] {
        let req = RtspRequest::builder(
            RtspMethod::Setup,
            "rtsps://127.0.0.1:322/live/mcast/streamid=0"
                .parse::<url::Url>()
                .unwrap(),
        )
        .version(RtspVersion::V1)
        .header(RtspHeader::CSeq, "1")
        .unwrap()
        .header(RtspHeader::Transport, transport)
        .unwrap()
        .build()
        .unwrap();
        let Err(err) = engine.prepare_setup(&req) else {
            panic!("RTSPS must reject {transport}");
        };
        assert!(
            matches!(
                err,
                crate::errors::RtspServerError::SetupRejected(RtspStatus::UnsupportedTransport)
            ),
            "RTSPS must reject {transport} with 461, got {err:?}"
        );
    }
}
