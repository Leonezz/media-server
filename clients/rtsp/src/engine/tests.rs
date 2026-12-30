use std::{
    net::Ipv4Addr,
    time::{SystemTime, UNIX_EPOCH},
};

use client_utils::tap::{MemoryTap, NoopTap, TapQosEvent};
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

mod vvc_sources;

fn drain_client_messages(engine: &mut RtspClientEngine, now: Instant) -> Vec<RtspMessage> {
    let mut raw = BytesMut::from(engine.out_buf());
    engine.on_outbound_written(now, raw.len());
    let mut codec = RtspMessageFramed::default();
    let mut out = Vec::new();
    while let Some(msg) = codec.decode(&mut raw).unwrap() {
        out.push(msg);
    }
    assert!(raw.is_empty());
    out
}

fn encode_server_msg(msg: RtspMessage) -> BytesMut {
    let mut dst = BytesMut::new();
    RtspMessageFramed::default().encode(msg, &mut dst).unwrap();
    dst
}

fn staged_udp_play(now: Instant, mux: bool) -> RtspClientEngine {
    let target = RtspTargetUrl::parse("rtsp://127.0.0.1/live/audio").unwrap();
    let mut sdp = String::from(
        "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=audio\r\nt=0 0\r\n\
         m=audio 0 RTP/AVP 111\r\na=rtpmap:111 opus/48000/2\r\na=control:track1\r\n",
    );
    if mux {
        sdp.push_str("a=rtcp-mux\r\n");
    }
    let plan = crate::sdp::parse_describe_presentation(&sdp, &target.request_uri).unwrap();
    let mut engine = RtspClientEngine::new_play(
        target,
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        RtspClientEngineConfig {
            transport: RtspTransportPreference::UdpUnicast,
            ..Default::default()
        },
        ClockAnchor::new(now, UNIX_EPOCH),
        now,
    );
    let mut tap = MemoryTap::new();
    engine.presentation = Some(plan);
    engine.begin_track_setup(now, 0, &mut tap).unwrap();
    assert!(matches!(
        engine.step(now, &mut tap).unwrap(),
        Some(RtspClientEvent::NeedUdpPorts { track_index: 0 })
    ));
    engine
        .provide_udp_ports(
            now,
            0,
            (
                "127.0.0.1:5000".parse().unwrap(),
                "127.0.0.1:5001".parse().unwrap(),
            ),
            &mut tap,
        )
        .unwrap();
    let setup = drain_client_messages(&mut engine, now);
    let [RtspMessage::Request(setup)] = setup.as_slice() else {
        panic!("expected SETUP")
    };
    let offer = setup.headers().transport().unwrap();
    assert_eq!(offer.rtcp_mux, mux);
    assert_eq!(
        offer.client_port,
        Some(rtsp_formats::header::transport::TransportPorts::Pair(
            5000, 5001
        ))
    );
    engine
}

#[test]
fn muxed_rr_is_sent_before_play_and_progress_distinguishes_udp_from_media() {
    use wire_codec::WireDecode;

    let now = Instant::now();
    let mut engine = staged_udp_play(now, true);
    let mut tap = MemoryTap::new();
    engine.feed_inbound(now, b"RTSP/1.0 200 OK\r\nCSeq: 1\r\nSession: opaque\r\nTransport: RTP/AVP;unicast;RTCP-mux;client_port=5000;server_port=6000\r\n\r\n");
    assert!(matches!(
        engine.step(now, &mut tap).unwrap(),
        Some(RtspClientEvent::TrackSetupCompleted { .. })
    ));
    assert!(engine.session_established());
    assert!(engine.play_started_ms().is_none());
    assert!(engine.step(now, &mut tap).unwrap().is_none());
    assert!(
        engine.out_buf().is_empty(),
        "PLAY must wait for the RR write"
    );
    let packet = engine.pending_udp().unwrap();
    assert!(packet.is_rtcp);
    assert_eq!(packet.remote_addr.port(), 6000);
    let compound = RtcpCompoundPacket::decode_exact(&packet.payload[..]).unwrap();
    assert!(matches!(
        compound.packets(),
        [
            RtcpPacket::ReceiverReport(_),
            RtcpPacket::SourceDescription(_)
        ]
    ));
    let report = engine.track_reports();
    assert!(report[0].transport.rtcp_mux());
    assert_eq!(report[0].progress.udp_rtcp_sent, 0);
    let committed = now + Duration::from_millis(7);
    engine.pop_outbound_udp(committed).unwrap();
    assert!(engine.step(committed, &mut tap).unwrap().is_none());
    assert!(
        matches!(drain_client_messages(&mut engine, committed).as_slice(), [RtspMessage::Request(r)] if r.method() == RtspMethod::Play)
    );
    let playing = committed + Duration::from_millis(7);
    engine.feed_inbound(
        playing,
        b"RTSP/1.0 200 OK\r\nCSeq: 2\r\nSession: opaque\r\n\r\n",
    );
    assert!(matches!(
        engine.step(playing, &mut tap).unwrap(),
        Some(RtspClientEvent::PlayStarted { .. })
    ));
    assert_eq!(engine.play_started_ms(), Some(14));

    // All four datagrams arrive at the same RTP socket. A malformed RTP
    // header and a valid packet with a mismatched PT must remain distinct.
    let rr = [
        0x80, 201, 0, 1, 1, 2, 3, 4, 0x81, 202, 0, 2, 1, 2, 3, 4, 1, 1, b's', 0,
    ];
    let mut speech = [0x80, 0xEE, 0, 1, 0, 0, 0, 0, 1, 2, 3, 4, 0xF8, 0xFF, 0xFE];
    for packet in [rr.as_slice(), &[0x80], speech.as_slice()] {
        engine
            .handle_udp_datagram(playing, 0, false, packet, &mut tap)
            .unwrap();
    }
    assert!(!engine.has_accepted_rtp());
    speech[1] = 0xEF;
    speech[3] = 2;
    let sample = playing + Duration::from_millis(5);
    engine
        .handle_udp_datagram(sample, 0, false, &speech, &mut tap)
        .unwrap();
    assert!(engine.has_accepted_rtp());
    let progress = engine.track_reports()[0].progress;
    assert_eq!(progress.first_udp_rtcp_sent_ms, Some(7));
    assert_eq!(progress.first_datagram_ms, Some(14));
    assert_eq!(progress.udp_rtcp_datagrams, 1);
    assert_eq!(progress.udp_rtp_datagrams, 3);
    assert_eq!(progress.rtcp_packets_received, 1);
    assert_eq!(progress.rtp_packets_received, 2);
    assert_eq!(progress.unexpected_payload_type, 1);
    assert_eq!(progress.rtp_packets_accepted, 1);
    assert_eq!(progress.first_sample_ms, Some(19));
    assert_eq!(progress.first_random_access_ms, Some(19));
}

#[test]
fn mux_rejection_reuses_pair_once_and_never_implicitly_switches_to_tcp() {
    let now = Instant::now();
    let mut tap = MemoryTap::new();
    for rejected in [false, true] {
        let mut engine = staged_udp_play(now, true);
        if rejected {
            engine.feed_inbound(
                now,
                b"RTSP/1.0 461 Unsupported Transport\r\nCSeq: 1\r\n\r\n",
            );
            assert!(engine.step(now, &mut tap).unwrap().is_none());
            let retry = drain_client_messages(&mut engine, now);
            let [RtspMessage::Request(retry)] = retry.as_slice() else {
                panic!("expected SETUP")
            };
            let offer = retry.headers().transport().unwrap();
            assert!(!offer.rtcp_mux);
            assert_eq!(
                offer.client_port,
                Some(rtsp_formats::header::transport::TransportPorts::Pair(
                    5000, 5001
                ))
            );
        }
        let (seq, ports) = if rejected {
            (2, "client_port=5000-5001;server_port=6000-6001")
        } else {
            (1, "client_port=5000;server_port=6000")
        };
        let response = format!(
            "RTSP/1.0 200 OK\r\nCSeq: {seq}\r\nSession: opaque\r\nTransport: RTP/AVP;unicast;{ports}\r\n\r\n"
        );
        engine.feed_inbound(now, response.as_bytes());
        assert!(matches!(
            engine.step(now, &mut tap).unwrap(),
            Some(RtspClientEvent::TrackSetupCompleted { .. })
        ));
        assert!(!engine.track_reports()[0].transport.rtcp_mux());
        assert!(!engine.has_pending_udp());
        assert_eq!(engine.phase(), RtspClientPhase::WaitingPlay);
    }
    for (mux, invalid) in [
        (false, "RTP/AVP;unicast;RTCP-mux;server_port=6000"),
        (true, "RTP/AVP/TCP;unicast;interleaved=0-1"),
        (
            true,
            "RTP/AVP;unicast;RTCP-mux;client_port=5002;server_port=6000",
        ),
        (true, "RTP/AVP;unicast;RTCP-mux;server_port=6000-6001"),
        (true, "RTP/AVP;unicast;server_port=6000-6000"),
        (
            true,
            "RTP/AVP;unicast;server_port=6000-6000;server_port=6000",
        ),
        (true, "RTP/AVP;unicast;server_port=6001"),
        (true, "RTP/AVP;unicast;RTCP-mux;server_port=0"),
    ] {
        let mut engine = staged_udp_play(now, mux);
        let response = format!(
            "RTSP/1.0 200 OK\r\nCSeq: 1\r\nSession: opaque\r\nTransport: {invalid}\r\n\r\n"
        );
        engine.feed_inbound(now, response.as_bytes());
        assert!(engine.step(now, &mut tap).is_err(), "{invalid}");
        assert!(engine.track_reports().is_empty());
        assert!(!engine.has_pending_udp());
    }
}

#[test]
fn rtsp_2_setup_response_cannot_infer_a_legacy_companion_port() {
    let now = Instant::now();
    let mut engine = staged_udp_play(now, false);
    let mut tap = MemoryTap::new();
    engine.feed_inbound(now,b"RTSP/2.0 200 OK\r\nCSeq: 1\r\nSession: opaque\r\nTransport: RTP/AVP;unicast;server_port=6000\r\n\r\n");
    assert!(engine.step(now, &mut tap).is_err());
    assert!(engine.track_reports().is_empty());
    assert!(!engine.has_pending_udp());
}

#[test]
fn only_the_matching_final_keepalive_rejection_is_delivered_to_the_driver() {
    let now = Instant::now();
    let mut engine = RtspClientEngine::new_play(
        RtspTargetUrl::parse("rtsp://127.0.0.1/live/sample?token=PRIVATE").unwrap(),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        RtspClientEngineConfig::default(),
        ClockAnchor::new(now, UNIX_EPOCH),
        now,
    );
    let mut tap = MemoryTap::new();
    engine.phase = RtspClientPhase::Playing;
    engine.server_methods = vec![RtspMethod::Options];
    engine.send_keepalive(now, &mut tap).unwrap();
    drain_client_messages(&mut engine, now);
    for reply in [
        b"RTSP/1.0 100 Continue\r\nCSeq: 1\r\n\r\n".as_slice(),
        b"RTSP/1.0 454 Session Not Found\r\nCSeq: 99\r\n\r\n",
    ] {
        engine.feed_inbound(now, reply);
        assert!(engine.step(now, &mut tap).unwrap().is_none());
    }
    let rejection = b"RTSP/1.0 454 Session Not Found\r\nCSeq: 1\r\nSession: PRIVATE\r\n\r\n";
    engine.feed_inbound(now, rejection);
    let Some(RtspClientEvent::KeepaliveRejected(error)) = engine.step(now, &mut tap).unwrap()
    else {
        panic!("expected keepalive rejection");
    };
    assert_eq!(error.method, "OPTIONS");
    assert_eq!(error.status, RtspStatus::SessionNotFound);
    assert_eq!(error.cseq, 1);
    assert!(!format!("{error} {error:?}").contains("PRIVATE"));
    engine.feed_inbound(now, rejection);
    assert!(engine.step(now, &mut tap).unwrap().is_none());
    assert!(engine.is_playing());
}

#[test]
fn malformed_challenge_preserves_the_dialog_error_and_keeps_background_playback_alive() {
    use client_utils::errors::AuthChallengeError;
    use yams_diagnostics::{DiagnosticReport, find_source};

    let now = Instant::now();
    for keepalive in [false, true] {
        let mut engine = RtspClientEngine::new_play(
            RtspTargetUrl::parse("rtsp://alice:PRIVATE_PASS@127.0.0.1/live?token=PRIVATE").unwrap(),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            RtspClientEngineConfig::default(),
            ClockAnchor::new(now, UNIX_EPOCH),
            now,
        );
        let mut tap = MemoryTap::new();
        if keepalive {
            engine.phase = RtspClientPhase::Playing;
            engine.server_methods = vec![RtspMethod::Options];
            engine.send_keepalive(now, &mut tap).unwrap();
        } else {
            engine.step(now, &mut tap).unwrap();
        }
        assert_eq!(drain_client_messages(&mut engine, now).len(), 1);
        let reply = b"RTSP/1.0 401 Unauthorized\r\nCSeq: 1\r\nWWW-Authenticate: Digest realm=\"PRIVATE_REALM\"\r\n\r\n";
        engine.feed_inbound(now, reply);
        let result = engine.step(now, &mut tap);
        if keepalive {
            let Some(RtspClientEvent::KeepaliveRejected(error)) = result.unwrap() else {
                panic!("expected a recoverable keepalive rejection");
            };
            assert!(engine.is_playing());
            assert_eq!(
                find_source::<AuthChallengeError>(&error),
                Some(&AuthChallengeError::MissingNonce)
            );
            assert_eq!(error.cseq, 1);
            assert!(!format!("{error:?} {error}").contains("PRIVATE"));
        } else {
            let error = result.unwrap_err();
            assert!(matches!(error, RtspClientError::AuthChallenge(_)));
            assert_eq!(
                find_source::<AuthChallengeError>(&error),
                Some(&AuthChallengeError::MissingNonce)
            );
            let report = DiagnosticReport::capture(&error);
            assert_eq!(report.code(), "auth.digest_missing_nonce");
            let output = format!("{report} {error} {error:?}");
            for fact in ["rtsp.challenge", "method=OPTIONS", "cseq=1", "status=401"] {
                assert!(output.contains(fact), "{output}");
            }
            assert!(!output.contains("PRIVATE"));
        }
        assert!(engine.out_buf().is_empty());
    }
}

#[test]
fn pausing_input_preserves_write_stall_and_restarts_only_the_read_watchdog() {
    let now = Instant::now();
    let read = Duration::from_secs(1);
    let write = Duration::from_secs(3);
    let mut engine = RtspClientEngine::new_play(
        RtspTargetUrl::parse("rtsp://127.0.0.1/live/sample").unwrap(),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        RtspClientEngineConfig {
            read_timeout: read,
            write_timeout: write,
            ..Default::default()
        },
        ClockAnchor::new(now, UNIX_EPOCH),
        now,
    );
    let mut tap = MemoryTap::new();
    engine.step(now, &mut tap).unwrap();
    assert_eq!(engine.poll_timeout(), Some(now + read));
    engine.pause_read_idle();
    assert_eq!(engine.poll_timeout(), Some(now + write));
    assert_eq!(
        engine.handle_timeout(now + read, 1.0, &mut tap).unwrap(),
        None
    );
    assert_eq!(
        engine.handle_timeout(now + write, 1.0, &mut tap).unwrap(),
        Some(RtspClientTimeout::WriteStall)
    );
    drain_client_messages(&mut engine, now + write);
    assert_eq!(engine.poll_timeout(), None);
    engine.resume_read_idle(now + write);
    assert_eq!(engine.poll_timeout(), Some(now + write + read));
    assert_eq!(
        engine
            .handle_timeout(now + write + read, 1.0, &mut tap)
            .unwrap(),
        Some(RtspClientTimeout::ReadIdle)
    );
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
fn aggregated_audio_config_and_samples_share_the_source_packet() {
    use rtp_formats::{header::RtpHeaderBuilder, packet::RtpTrivialPacket};

    let now = Instant::now();
    let mut mp3 = [0u8; 417];
    mp3[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0x00]);
    let ac3 = include_bytes!("../../../../codec/ac3/tests/surround.ac3");
    for (pt, encoding, mut payload, sample) in [
        (14u8, "MPA/90000", vec![0; 4], mp3.as_slice()),
        (105, "AC3/48000/6", vec![0, 2], ac3.as_slice()),
    ] {
        let target = RtspTargetUrl::parse("rtsp://127.0.0.1/live/audio").unwrap();
        let sdp = format!(
            "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=audio\r\nt=0 0\r\n\
             m=audio 0 RTP/AVP {pt}\r\na=rtpmap:{pt} {encoding}\r\na=control:track1\r\n"
        );
        let plan = crate::sdp::parse_describe_presentation(&sdp, &target.request_uri).unwrap();
        let mut engine = RtspClientEngine::new_play(
            target,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            RtspClientEngineConfig::default(),
            ClockAnchor::new(now, UNIX_EPOCH),
            now,
        );
        engine.presentation = Some(plan);
        let setup = RtspResponse::builder(RtspStatus::OK)
            .header(RtspHeader::Transport, "RTP/AVP/TCP;unicast;interleaved=0-1")
            .unwrap()
            .build()
            .unwrap();
        engine
            .commit_track_setup(now, 0, &setup, &mut NoopTap)
            .unwrap();
        engine.phase = RtspClientPhase::Playing;

        payload.extend_from_slice(sample);
        payload.extend_from_slice(sample);
        let header = RtpHeaderBuilder::new(pt.try_into().unwrap())
            .ssrc(123)
            .sequence_number(42)
            .timestamp(u32::MAX - 500)
            .marker(true)
            .build();
        let packet = RtpTrivialPacket::new(header, payload.into());
        let mut tap = MemoryTap::new();
        engine
            .process_inbound_track_packet(
                now,
                0,
                false,
                packet.encode_to_bytes().unwrap(),
                &mut tap,
            )
            .unwrap();

        let events = tap.snapshot();
        let [
            (_, TapEvent::TransportUnit { id, .. }),
            (
                _,
                TapEvent::Qos(TapQosEvent::RtpAdmission {
                    source,
                    decision: client_utils::tap::TapRtpAdmission::Accepted,
                    ..
                }),
            ),
            lineage @ ..,
        ] = events.as_slice()
        else {
            panic!("expected the admitted source RTP packet");
        };
        assert_eq!(source.unit, *id);
        assert_eq!(source.generation, Some(*id));
        assert_eq!(lineage.len(), 3, "{encoding}");
        for (_, event) in lineage {
            let TapEvent::Qos(TapQosEvent::FrameLineage {
                units,
                missing_fragments,
                ..
            }) = event
            else {
                panic!("expected frame lineage");
            };
            assert_eq!(units.as_slice(), &[*id], "{encoding}");
            assert_eq!(*missing_fragments, 0);
        }
    }
}

pub(crate) const AAC_PLAY_SDP: &str = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=audio\r\nt=0 0\r\n\
           m=audio 0 RTP/AVP 98\r\na=rtpmap:98 MPEG4-GENERIC/48000/2\r\n\
           a=fmtp:98 streamtype=5;profile-level-id=1;mode=AAC-hbr;config=1194;\
           sizeLength=13;indexLength=3;indexDeltaLength=3;constantDuration=960;\
           maxDisplacement=76800;de-interleaveBufferSize=80\r\na=control:track1\r\n";

fn aac_play_engine(now: Instant) -> RtspClientEngine {
    play_engine_with_sdp(now, AAC_PLAY_SDP)
}

fn play_engine_with_sdp(now: Instant, sdp: &str) -> RtspClientEngine {
    let target = RtspTargetUrl::parse("rtsp://127.0.0.1/live/audio").unwrap();
    let plan = crate::sdp::parse_describe_presentation(sdp, &target.request_uri).unwrap();
    let mut engine = RtspClientEngine::new_play(
        target,
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        RtspClientEngineConfig {
            reorder_capacity: 64,
            ..Default::default()
        },
        ClockAnchor::new(now, UNIX_EPOCH),
        now,
    );
    let tracks = plan.tracks.len();
    engine.presentation = Some(plan);
    for idx in 0..tracks {
        let setup = RtspResponse::builder(RtspStatus::OK)
            .header(
                RtspHeader::Transport,
                format!(
                    "RTP/AVP/TCP;unicast;interleaved={}-{}",
                    idx * 2,
                    idx * 2 + 1
                ),
            )
            .unwrap()
            .build()
            .unwrap();
        engine
            .commit_track_setup(now, idx, &setup, &mut NoopTap)
            .unwrap();
    }
    engine.phase = RtspClientPhase::Playing;
    engine
}

#[test]
fn diagnostics_without_frames_are_logged_once_on_push_watchdog_and_eof() {
    use client_utils::tap::NoopTap;
    use rtp_formats::{header::RtpHeaderBuilder, packet::RtpTrivialPacket};

    let now = Instant::now();
    let send = |engine: &mut RtspClientEngine, pt: u8, seq, payload: &'static [u8]| {
        let header = RtpHeaderBuilder::new(pt.try_into().unwrap())
            .ssrc(123)
            .sequence_number(seq)
            .timestamp(u32::from(seq) * 960)
            .marker(true)
            .build();
        let raw = RtpTrivialPacket::new(header, payload.into())
            .encode_to_bytes()
            .unwrap();
        engine
            .process_inbound_track_packet(now, 0, false, raw, &mut NoopTap)
            .unwrap();
    };
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(logs.writer())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let mut engine = aac_play_engine(now);
    for seq in 1..=5 {
        send(&mut engine, 97, seq, b"PRIVATE_RTP_PAYLOAD");
    }
    assert_eq!(engine.frames_received, 0);
    let output = logs.contents();
    assert_eq!(
        output.matches("operation=\"rtp.ingest\"").count(),
        3,
        "{output}"
    );
    for count in [1, 2, 4] {
        assert!(output.contains(&format!("count={count} ")));
    }
    for (i, eof) in [false, true].into_iter().enumerate() {
        let mut engine = aac_play_engine(now);
        // A malformed AU header sits behind a sequence gap. It is rejected
        // only when the watchdog or the clean EOF drain releases it.
        send(&mut engine, 98, 0, &[0, 16, 0, 8, 1]);
        send(&mut engine, 98, 2, &[0xff]);
        let rejected = || {
            logs.contents()
                .matches("operation=\"rtp.depacketize\"")
                .count()
        };
        assert_eq!(rejected(), i);
        if !eof {
            engine
                .handle_timeout(now + engine.config.max_gap_wait, 1., &mut NoopTap)
                .unwrap();
            assert_eq!(rejected(), i + 1);
        }
        assert!(engine.finish_ingest(now, &mut NoopTap));
        assert!(engine.finish_ingest(now, &mut NoopTap));
        assert_eq!(rejected(), i + 1);
    }
    assert!(!logs.contents().contains("PRIVATE_RTP_PAYLOAD"));
}

pub(crate) fn aggregate_aac(ssrc: u32, seq: u16) -> Bytes {
    use rtp_formats::{header::RtpHeaderBuilder, packet::RtpTrivialPacket};

    let header = RtpHeaderBuilder::new(98.try_into().unwrap())
        .ssrc(ssrc)
        .sequence_number(seq)
        .timestamp(u32::from(seq) * 200 * 960)
        .marker(true)
        .build();
    let mut payload = 3200u16.to_be_bytes().to_vec();
    payload.extend_from_slice(&[0, 8].repeat(200));
    payload.extend_from_slice(&[seq as u8; 200]);
    RtpTrivialPacket::new(header, payload.into())
        .encode_to_bytes()
        .unwrap()
}

#[test]
fn aac_batches_resume_after_delivery_and_finish_once() {
    use client_utils::tap::NoopTap;
    let now = Instant::now();
    for eof in [false, true] {
        let mut engine = aac_play_engine(now);
        let mut tap = NoopTap;
        let mut send = |seq: u16| {
            engine
                .process_inbound_track_packet(now, 0, false, aggregate_aac(123, seq), &mut tap)
                .unwrap();
        };
        send(0);
        for seq in 2..=43 {
            send(seq);
        }
        if eof {
            assert!(!engine.finish_ingest(now, &mut tap));
            assert_eq!(engine.frames_received, 1 + 42 * 200);
            assert!(engine.finish_ingest(now, &mut tap));
            assert_eq!(engine.frames_received, 1 + 43 * 200);
        } else {
            send(1);
            assert_eq!(engine.frames_received, 1 + 42 * 200);
            assert_eq!(engine.poll_timeout(), Some(now));
            engine.pause_read_idle();
            assert!(engine.poll_timeout().is_none_or(|due| due > now));
            engine.handle_timeout(now, 1., &mut tap).unwrap();
            assert_eq!(engine.frames_received, 1 + 42 * 200);
            engine.resume_read_idle(now);
            assert_eq!(engine.poll_timeout(), Some(now));
            engine.handle_timeout(now, 1., &mut tap).unwrap();
            assert_eq!(engine.frames_received, 1 + 44 * 200);
            assert!(engine.finish_ingest(now, &mut tap));
        }
        let delivered = engine.frames_received;
        assert!(engine.finish_ingest(now, &mut tap));
        assert_eq!(engine.frames_received, delivered);
    }
}

#[test]
fn interleaved_source_change_waits_for_the_ready_aac_suffix_only() {
    use client_utils::tap::NoopTap;

    let next_source = Some((456, 80));
    for (pause, replacement) in [
        (Duration::ZERO, next_source),
        (DEFAULT_INGEST_MAX_GAP_WAIT * 2, next_source),
        (DEFAULT_INGEST_MAX_GAP_WAIT * 2, None),
    ] {
        let now = Instant::now();
        let mut engine = aac_play_engine(now);
        let mut tap = NoopTap;
        for seq in [0].into_iter().chain(2..=43).chain([45]) {
            engine
                .process_inbound_track_packet(now, 0, false, aggregate_aac(123, seq), &mut tap)
                .unwrap();
        }
        // The repair and next source are already buffered by the same read.
        // 42 and 43 are ready after the first batch. 45 still waits for 44.
        for (ssrc, seq) in [(123, 1)].into_iter().chain(replacement) {
            let packet = RtspInterleavedPacket::try_new(0, aggregate_aac(ssrc, seq)).unwrap();
            engine.feed_inbound(now, &encode_server_msg(RtspMessage::Interleaved(packet)));
        }
        let mut samples = Vec::new();
        let mut frame_seq = 0;
        let mut drain = |at: Instant, engine: &mut RtspClientEngine, samples: &mut Vec<u8>| {
            while let Some(event) = engine.step(at, &mut NoopTap).unwrap() {
                match event {
                    RtspClientEvent::MediaFrame(item) => {
                        assert_eq!(item.frame_seq, frame_seq);
                        frame_seq += 1;
                        if let MediaFrame::Audio { payload, .. } = item.frame {
                            samples.push(payload[0]);
                        }
                    }
                    RtspClientEvent::RtpDiscontinuity { .. } => panic!("gap across sources"),
                    _ => {}
                }
            }
        };
        drain(now, &mut engine, &mut samples);
        assert_eq!(samples.len(), 42 * 200);
        assert_eq!(engine.poll_timeout(), Some(now));
        engine.pause_read_idle();
        let resumed = now + pause;
        engine.handle_timeout(resumed, 1., &mut tap).unwrap();
        drain(resumed, &mut engine, &mut samples);
        assert_eq!(samples.len(), 42 * 200);
        engine.resume_read_idle(resumed);
        engine.handle_timeout(resumed, 1., &mut tap).unwrap();
        drain(resumed, &mut engine, &mut samples);
        if replacement.is_none() {
            // The ready suffix takes one turn, without renewing the real gap.
            assert_eq!(samples.len(), 44 * 200);
            assert_eq!(
                engine.poll_timeout(),
                Some(now + DEFAULT_INGEST_MAX_GAP_WAIT)
            );
            engine.handle_timeout(resumed, 1., &mut tap).unwrap();
            assert!(matches!(
                engine.step(resumed, &mut tap).unwrap(),
                Some(RtspClientEvent::RtpDiscontinuity {
                    cause: rtp_formats::errors::ReassemblyError::SequenceGap {
                        expected: 44,
                        received: 45
                    },
                    ..
                })
            ));
            continue;
        }
        assert!(engine.finish_ingest(resumed, &mut tap));
        drain(resumed, &mut engine, &mut samples);
        let (packets, remainder) = samples.as_chunks::<200>();
        assert!(remainder.is_empty());
        assert_eq!(packets.len(), 45);
        for (packet, seq) in packets.iter().zip((0..=43).chain([80])) {
            assert_eq!(packet, &[seq; 200]);
        }
    }
}

#[test]
fn rtsp_handoff_814_paused_tail_only_yields_to_complete_buffered_rtp() {
    use client_utils::tap::NoopTap;

    let interleaved = |channel, ssrc, seq| {
        let packet = RtspInterleavedPacket::try_new(channel, aggregate_aac(ssrc, seq)).unwrap();
        encode_server_msg(RtspMessage::Interleaved(packet))
    };
    let mut partial = interleaved(0, 456, 80);
    partial.truncate(partial.len() - 1);
    let mut other_then_repair = interleaved(2, 456, 80);
    other_then_repair.extend_from_slice(&interleaved(0, 123, 44));
    for (buffered, ready) in [
        (BytesMut::new(), false),
        (partial, false),
        (interleaved(1, 456, 80), false), // RTCP channel
        (interleaved(2, 456, 80), false), // unmapped channel
        (other_then_repair, true),
        (interleaved(0, 123, 44), true),
        (interleaved(0, 456, 80), true),
    ] {
        let now = Instant::now();
        let mut engine = aac_play_engine(now);
        let mut tap = NoopTap;
        for seq in [0].into_iter().chain(2..=43).chain([45, 1]) {
            engine
                .process_inbound_track_packet(now, 0, false, aggregate_aac(123, seq), &mut tap)
                .unwrap();
        }
        engine.feed_inbound(now, &buffered);
        while engine.step(now, &mut tap).unwrap().is_some() {}
        assert_eq!(engine.pending_ingest(), Some(0));
        engine.handle_timeout(now, 1., &mut tap).unwrap();
        assert_eq!(engine.pending_ingest(), None);
        // The suffix now belongs to the event queue. Block again midway
        // through delivery, without consuming the next interleaved input.
        assert!(matches!(
            engine.step(now, &mut tap).unwrap(),
            Some(RtspClientEvent::MediaFrame(item)) if item.frame_seq == 1 + 42 * 200
        ));
        engine.pause_read_idle();
        let due = now + DEFAULT_INGEST_MAX_GAP_WAIT;
        if ready {
            assert!(engine.poll_timeout().is_none_or(|deadline| deadline > due));
        } else {
            assert_eq!(engine.poll_timeout(), Some(due));
        }
        engine.handle_timeout(due, 1., &mut tap).unwrap();
        assert_eq!(
            engine.track_reports()[0].progress.rtp_sequence_gaps,
            u64::from(!ready)
        );
        if ready {
            engine.resume_read_idle(due);
            while let Some(event) = engine.step(due, &mut tap).unwrap() {
                assert!(!matches!(event, RtspClientEvent::RtpDiscontinuity { .. }));
            }
            assert_eq!(engine.track_reports()[0].progress.rtp_sequence_gaps, 0);
            assert!(engine.in_buf.is_empty());
        }
    }
}

#[test]
fn rtsp_handoff_814_keepalive_before_buffered_repair_preserves_the_gap_cursor() {
    use client_utils::tap::NoopTap;

    let now = Instant::now();
    let mut engine = aac_play_engine(now);
    let mut tap = NoopTap;
    engine.send_keepalive(now, &mut tap).unwrap();
    assert_eq!(drain_client_messages(&mut engine, now).len(), 1);
    // Release 1 and 2 while 4 waits for 3. The sink can stall on the
    // first released AU before step reaches the next control message.
    for seq in [0, 2, 4] {
        engine
            .process_inbound_track_packet(now, 0, false, aggregate_aac(123, seq), &mut tap)
            .unwrap();
    }
    while engine.step(now, &mut tap).unwrap().is_some() {}
    engine
        .process_inbound_track_packet(now, 0, false, aggregate_aac(123, 1), &mut tap)
        .unwrap();
    let mut input =
        BytesMut::from(&b"RTSP/1.0 200 OK\r\nCSeq: 1\r\nContent-Length: 4\r\n\r\nok\r\n"[..]);
    let packet = RtspInterleavedPacket::try_new(0, aggregate_aac(123, 3)).unwrap();
    input.extend_from_slice(&encode_server_msg(RtspMessage::Interleaved(packet)));
    engine.feed_inbound(now, &input);
    assert!(matches!(
        engine.step(now, &mut tap).unwrap(),
        Some(RtspClientEvent::MediaFrame(_))
    ));
    engine.pause_read_idle();
    let due = now + DEFAULT_INGEST_MAX_GAP_WAIT;
    assert!(engine.poll_timeout().is_none_or(|deadline| deadline > due));
    engine.handle_timeout(due, 1., &mut tap).unwrap();
    assert_eq!(engine.in_buf, input);
    assert_eq!(engine.track_reports()[0].progress.rtp_sequence_gaps, 0);
    engine.resume_read_idle(due);
    while let Some(event) = engine.step(due, &mut tap).unwrap() {
        assert!(!matches!(event, RtspClientEvent::RtpDiscontinuity { .. }));
    }
    assert!(engine.in_buf.is_empty());
    assert_eq!(engine.track_reports()[0].progress.media_samples, 5 * 200);
}

#[test]
fn rtsp_handoff_814_resuming_one_track_preserves_another_tracks_buffered_repair() {
    use client_utils::tap::NoopTap;

    let (_, section) = AAC_PLAY_SDP.split_once("m=audio").unwrap();
    let sdp = format!(
        "{AAC_PLAY_SDP}m=audio{}",
        section.replace("track1", "track2")
    );
    // Either track may be polled first. An overdue gap can also be
    // observed after just a long batch, without an explicit sink stall.
    for (batch, gap, stall) in [(0, 1, true), (1, 0, true), (0, 1, false)] {
        let now = Instant::now();
        let mut engine = play_engine_with_sdp(now, &sdp);
        let mut tap = NoopTap;
        for seq in [10, 12] {
            engine
                .process_inbound_track_packet(now, gap, false, aggregate_aac(456, seq), &mut tap)
                .unwrap();
        }
        for seq in [0].into_iter().chain(2..=43) {
            engine
                .process_inbound_track_packet(now, batch, false, aggregate_aac(123, seq), &mut tap)
                .unwrap();
        }
        while engine.step(now, &mut tap).unwrap().is_some() {}
        // One TCP read releases a large batch and contains the other repair.
        let mut read = BytesMut::new();
        for (track, ssrc, seq) in [(batch, 123, 1), (gap, 456, 11)] {
            let channel = u8::try_from(track * 2).unwrap();
            let packet = RtspInterleavedPacket::try_new(channel, aggregate_aac(ssrc, seq)).unwrap();
            read.extend_from_slice(&encode_server_msg(RtspMessage::Interleaved(packet)));
        }
        engine.feed_inbound(now, &read);
        assert!(matches!(
            engine.step(now, &mut tap).unwrap(),
            Some(RtspClientEvent::MediaFrame(_))
        ));
        assert_eq!(engine.pending_ingest(), Some(batch));
        let resumed = now + DEFAULT_INGEST_MAX_GAP_WAIT * 2;
        if stall {
            engine.pause_read_idle();
            engine.handle_timeout(resumed, 1., &mut tap).unwrap();
            assert_eq!(engine.track_reports()[gap].progress.rtp_sequence_gaps, 0);
            engine.resume_read_idle(resumed);
        }
        while engine.step(resumed, &mut tap).unwrap().is_some() {}
        assert_eq!(engine.pending_ingest(), Some(batch));
        assert!(!engine.in_buf.is_empty());
        assert_eq!(engine.poll_timeout(), Some(now));
        engine.handle_timeout(resumed, 1., &mut tap).unwrap();
        assert_eq!(engine.pending_ingest(), None);
        assert_eq!(engine.track_reports()[gap].progress.rtp_sequence_gaps, 0);
        let mut expected = [42, 43, 11, 12]
            .into_iter()
            .flat_map(|seq| std::iter::repeat_n(seq, 200));
        while let Some(event) = engine.step(resumed, &mut tap).unwrap() {
            let RtspClientEvent::MediaFrame(item) = event else {
                panic!("unexpected event after resuming")
            };
            let MediaFrame::Audio { payload, .. } = item.frame else {
                panic!("expected an AAC sample")
            };
            assert_eq!(Some(payload[0]), expected.next());
        }
        assert_eq!(expected.next(), None);
        assert!(engine.in_buf.is_empty());
        assert_eq!(engine.track_reports()[gap].progress.media_samples, 3 * 200);
        assert_eq!(
            engine.track_reports()[batch].progress.media_samples,
            44 * 200
        );

        // Once 11 has been consumed, a buffered packet on the batch track
        // must not conceal a new, genuinely missing packet on the other one.
        engine
            .process_inbound_track_packet(resumed, gap, false, aggregate_aac(456, 14), &mut tap)
            .unwrap();
        let channel = u8::try_from(batch * 2).unwrap();
        let packet = RtspInterleavedPacket::try_new(channel, aggregate_aac(123, 44)).unwrap();
        engine.feed_inbound(
            resumed,
            &encode_server_msg(RtspMessage::Interleaved(packet)),
        );
        engine.pause_read_idle();
        let due = resumed + DEFAULT_INGEST_MAX_GAP_WAIT;
        assert_eq!(engine.poll_timeout(), Some(due));
        engine.handle_timeout(due, 1., &mut tap).unwrap();
        assert_eq!(engine.track_reports()[gap].progress.rtp_sequence_gaps, 1);
    }
}

#[test]
fn aac_lineage_follows_the_accepted_source_even_when_old_packets_arrive_late() {
    use rtp_formats::{header::RtpHeaderBuilder, packet::RtpTrivialPacket};

    let now = Instant::now();
    let mut engine = aac_play_engine(now);
    let mut tap = MemoryTap::new();
    let mut send = |ssrc, pt: u8, seq, ts, marker, id, size: usize| {
        let header = RtpHeaderBuilder::new(pt.try_into().unwrap())
            .ssrc(ssrc)
            .sequence_number(seq)
            .timestamp(ts)
            .marker(marker)
            .build();
        let mut payload = vec![0, 16, 2, 136]; // 81 bytes, AU-Index 0
        payload.resize(4 + size, id);
        let packet = if size == 0 {
            RtpTrivialPacket::new(header, Bytes::new()).with_padding(4)
        } else {
            RtpTrivialPacket::new(header, payload.into())
        };
        let raw = packet.encode_to_bytes().unwrap();
        engine
            .process_inbound_track_packet(now, 0, false, raw, &mut tap)
            .unwrap();
    };
    for i in 0..34u16 {
        send(123, 98, 100 + i, u32::from(i) * 960, true, i as u8, 81);
    }
    // Reuse the old source's timestamp and sequence. The retired SSRC
    // and an unnegotiated PT must not claim or reset the pending fragments.
    send(456, 98, 101, 960, false, 201, 1);
    send(123, 98, 401, 960, true, 202, 81);
    send(789, 97, 102, 960, true, 203, 81);
    // A foreign padding probe carries a negotiated PT. It cannot replace
    // the primary, introduce a gap or contribute to the pending sample.
    send(789, 98, 405, 960, false, 0, 0);
    send(456, 98, 102, 960, true, 201, 80);
    assert!(engine.finish_ingest(now, &mut tap));

    let events = tap.snapshot();
    let sources: Vec<_> = events
        .iter()
        .filter_map(|(_, e)| match e {
            TapEvent::TransportUnit { id, .. } => Some(*id),
            TapEvent::Qos(TapQosEvent::SequenceGap { .. }) => panic!("gap across RTP sources"),
            _ => None,
        })
        .collect();
    assert_eq!(sources.len(), 39);
    let decisions = events
        .iter()
        .filter_map(|(_, event)| match event {
            TapEvent::Qos(TapQosEvent::RtpAdmission {
                source, decision, ..
            }) => Some((source.unit, source.generation, *decision)),
            _ => None,
        })
        .collect::<Vec<_>>();
    use client_utils::tap::TapRtpAdmission::{
        Accepted, AuxiliaryRejected, RetiredSource, UnexpectedPayloadType,
    };
    assert_eq!(decisions[33], (sources[33], Some(sources[0]), Accepted));
    assert_eq!(
        &decisions[34..],
        &[
            (sources[34], Some(sources[34]), Accepted),
            (sources[35], None, RetiredSource),
            (sources[36], None, UnexpectedPayloadType),
            (sources[37], None, AuxiliaryRejected),
            (sources[38], Some(sources[34]), Accepted),
        ]
    );
    let mut audio = Vec::new();
    while let Some(event) = engine.step(now, &mut tap).unwrap() {
        if let RtspClientEvent::MediaFrame(item) = event
            && let MediaFrame::Audio { payload, .. } = item.frame
        {
            audio.push((item.frame_seq, payload));
        }
    }
    assert_eq!(audio.len(), 35);
    let (last, payload) = audio.last().unwrap();
    assert_eq!(payload.as_ref(), &[201; 81]);
    let (units, missing) = events
        .iter()
        .find_map(|(_, e)| match e {
            TapEvent::Qos(TapQosEvent::FrameLineage {
                frame_seq,
                units,
                missing_fragments,
                ..
            }) if frame_seq == last => Some((units, *missing_fragments)),
            _ => None,
        })
        .unwrap();
    assert_eq!(units.as_slice(), &[sources[34], sources[38]]);
    assert_eq!(missing, 0);
}

#[test]
fn interleaved_vvc_keeps_actual_contributors_through_bye_and_eof() {
    for bye in [false, true] {
        check_interleaved_vvc_end(bye);
    }
}

fn check_interleaved_vvc_end(bye: bool) {
    use client_utils::tap::TapTransportKind;
    use codec_vvc::VvcAnnexB;
    use rtp_formats::{
        codec::vvc::{VvcRtpPacket, VvcRtpPayload},
        header::RtpHeaderBuilder,
        packet::RtpTrivialPacket,
    };
    use wire_codec::WireDecode;

    let now = Instant::now();
    let mut engine = play_engine_with_sdp(
        now,
        "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=video\r\nt=0 0\r\n\
         m=video 0 RTP/AVP 108\r\na=rtpmap:108 H266/90000\r\n\
         a=fmtp:108 sprop-max-don-diff=9;sprop-depack-buf-bytes=1024;depack-buf-cap=1\r\n\
         a=control:track1\r\n",
    );
    let stream = VvcAnnexB::decode_exact(Bytes::from_static(include_bytes!(
        "../../../../analyzer/inputs/tests/vtm.vvc"
    )))
    .unwrap();
    let nals = stream.units();
    let aggregate = |range: std::ops::Range<usize>| {
        VvcRtpPayload::Aggregation(nals[range].iter().map(|r| r.nal.clone()).collect())
    };
    let mut tap = MemoryTap::new();
    // The IDR spans the wrap. A P picture occupies the intervening
    // sequence number and must not appear as a lost IDR fragment.
    for (seq, timestamp, marker, donl, payload) in [
        (
            65534,
            9000,
            false,
            6,
            VvcRtpPayload::Single(nals[6].nal.clone()),
        ),
        (65535, 12000, true, 7, aggregate(7..10)),
        (0, 9000, true, 0, aggregate(0..6)),
        (1, 15000, true, 13, aggregate(10..13)),
    ] {
        let header = RtpHeaderBuilder::new(108.try_into().unwrap())
            .ssrc(123)
            .sequence_number(seq)
            .timestamp(timestamp)
            .marker(marker)
            .build();
        let payload = VvcRtpPacket {
            donl: Some(donl),
            payload,
        }
        .encode_to_bytes()
        .unwrap();
        let bytes = RtpTrivialPacket::new(header, payload)
            .encode_to_bytes()
            .unwrap();
        engine
            .process_inbound_track_packet(now, 0, false, bytes, &mut tap)
            .unwrap();
    }
    assert_eq!(engine.frames_received, 2);
    if bye {
        // RR, CNAME and BYE for the primary SSRC. The control channel
        // remains open. Neither the RTCP packet nor a repeat contributes.
        let compound = Bytes::from_static(&[
            0x80, 201, 0, 1, 0, 0, 0, 123, 0x81, 202, 0, 2, 0, 0, 0, 123, 1, 1, b'x', 0, 0x81, 203,
            0, 1, 0, 0, 0, 123,
        ]);
        for _ in 0..2 {
            engine
                .process_inbound_track_packet(now, 0, true, compound.clone(), &mut tap)
                .unwrap();
            assert_eq!(engine.frames_received, 4);
        }
    }
    assert!(engine.finish_ingest(now, &mut tap));
    assert_eq!(engine.frames_received, 4);
    let events = tap.snapshot();
    let mut sources = Vec::new();
    let mut lineage = Vec::new();
    for (_, event) in &events {
        match event {
            TapEvent::TransportUnit {
                id,
                kind: TapTransportKind::Rtp { .. },
                ..
            } => sources.push(*id),
            TapEvent::Qos(TapQosEvent::FrameLineage {
                units,
                missing_fragments,
                ..
            }) => {
                assert_eq!(*missing_fragments, 0);
                lineage.push(units.as_slice());
            }
            TapEvent::Qos(TapQosEvent::SequenceGap { .. }) => panic!("gap at sequence wrap"),
            _ => {}
        }
    }
    assert_eq!(sources.len(), 4);
    assert_eq!(lineage.len(), 4);
    let idr = [sources[0], sources[2]];
    assert_eq!(lineage[0], idr);
    assert_eq!(lineage[1], idr);
    assert_eq!(lineage[2], [sources[1]]);
    assert_eq!(lineage[3], [sources[3]]);
    let mut pts = Vec::new();
    while let Some(event) = engine.step(now, &mut tap).unwrap() {
        if let RtspClientEvent::MediaFrame(item) = event
            && matches!(item.frame, MediaFrame::Video { .. })
        {
            pts.push(item.frame.get_presentation_timestamp_ns());
        }
    }
    assert_eq!(pts, [0, 33_333_333, 66_666_666]);
}

fn vvc_trace_engine(now: Instant, diff: u16) -> RtspClientEngine {
    play_engine_with_sdp(
        now,
        &format!(
            "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=video\r\nt=0 0\r\n\
         m=video 0 RTP/AVP 108\r\na=rtpmap:108 H266/90000\r\n\
         a=fmtp:108 sprop-max-don-diff={diff};sprop-depack-buf-bytes=65536\r\n\
         a=control:track1\r\n"
        ),
    )
}

fn vtm_nals() -> Vec<codec_vvc::VvcNalUnit> {
    use wire_codec::WireDecode;
    codec_vvc::VvcAnnexB::decode_exact(Bytes::from_static(include_bytes!(
        "../../../../analyzer/inputs/tests/vtm.vvc"
    )))
    .unwrap()
    .units()
    .iter()
    .map(|r| r.nal.clone())
    .collect()
}

fn vvc_trace_packet(
    ssrc: u32,
    seq: u16,
    ts: u32,
    marker: bool,
    donl: Option<u16>,
    payload: rtp_formats::codec::vvc::VvcRtpPayload,
) -> Bytes {
    use rtp_formats::{
        codec::vvc::VvcRtpPacket, header::RtpHeaderBuilder, packet::RtpTrivialPacket,
    };
    let header = RtpHeaderBuilder::new(108.try_into().unwrap())
        .ssrc(ssrc)
        .sequence_number(seq)
        .timestamp(ts)
        .marker(marker)
        .build();
    let payload = VvcRtpPacket { donl, payload }.encode_to_bytes().unwrap();
    RtpTrivialPacket::new(header, payload)
        .encode_to_bytes()
        .unwrap()
}

#[test]
fn vvc_bye_batches_keep_lineage_when_a_new_ssrc_reuses_a_packet_key() {
    use client_utils::tap::TapTransportKind;
    use rtp_formats::codec::vvc::VvcRtpPayload;
    let now = Instant::now();
    let mut engine = vvc_trace_engine(now, 1024);
    let key = VvcRtpPayload::Aggregation(vtm_nals()[..7].to_vec());
    let packet = |ssrc, seq: u16| {
        vvc_trace_packet(
            ssrc,
            seq,
            u32::from(seq) * 3000,
            true,
            Some(seq * 7),
            key.clone(),
        )
    };
    let mut tap = MemoryTap::new();
    for seq in 0..70 {
        engine
            .process_inbound_track_packet(now, 0, false, packet(123, seq), &mut tap)
            .unwrap();
    }
    let bye = Bytes::from_static(&[
        0x80, 201, 0, 1, 0, 0, 0, 123, 0x81, 202, 0, 2, 0, 0, 0, 123, 1, 1, b'x', 0, 0x81, 203, 0,
        1, 0, 0, 0, 123,
    ]);
    engine
        .process_inbound_track_packet(now, 0, true, bye, &mut tap)
        .unwrap();
    assert_eq!(engine.frames_received, 33);
    engine
        .process_inbound_track_packet(now, 0, false, packet(124, 65), &mut tap)
        .unwrap();
    assert!(!engine.finish_ingest(now, &mut tap));
    assert!(engine.finish_ingest(now, &mut tap));
    let mut packets = Vec::new();
    let mut lineage = Vec::new();
    for (_, event) in tap.snapshot() {
        match event {
            TapEvent::TransportUnit {
                id,
                kind: TapTransportKind::Rtp { .. },
                ..
            } => packets.push(id),
            TapEvent::Qos(TapQosEvent::FrameLineage {
                units,
                missing_fragments,
                ..
            }) => {
                assert_eq!(missing_fragments, 0);
                assert_eq!(units.len(), 1);
                lineage.push(units[0]);
            }
            TapEvent::Qos(TapQosEvent::SequenceGap { .. }) => {
                panic!("gap across the SSRC boundary")
            }
            _ => {}
        }
    }
    assert_eq!(packets.len(), 71);
    // The out-of-band state resets at the handoff. The two configurations
    // and their respective IDRs each point to their own source packet.
    assert_eq!(lineage.len(), 73);
    assert_eq!(lineage[0], packets[0]);
    assert_eq!(lineage[1..71], packets[..70]);
    assert_eq!(lineage[71..], [packets[70], packets[70]]);
}

#[test]
fn vvc_reused_timestamp_and_wrapped_sequence_resolve_to_the_new_accepted_packet() {
    use rtp_formats::codec::vvc::VvcRtpPayload;
    let now = Instant::now();
    let mut engine = vvc_trace_engine(now, 1);
    let mut tap = MemoryTap::new();
    let key = VvcRtpPayload::Aggregation(vtm_nals()[..7].to_vec());
    for (i, (seq, ts)) in [
        (0, 9000),
        (1, 12000),
        (22000, 15000),
        (44000, 18000),
        (0, 9000),
        (1, 21000),
    ]
    .into_iter()
    .enumerate()
    {
        let packet = vvc_trace_packet(123, seq, ts, true, Some(i as u16 * 7), key.clone());
        engine
            .process_inbound_track_packet(now, 0, false, packet.clone(), &mut tap)
            .unwrap();
        if i == 4 {
            // This actual duplicate must not replace the newly accepted packet.
            engine
                .process_inbound_track_packet(now, 0, false, packet, &mut tap)
                .unwrap();
        }
    }
    assert!(engine.finish_ingest(now, &mut tap));
    let mut packets = Vec::new();
    let mut pictures = Vec::new();
    for (_, event) in tap.snapshot() {
        match event {
            TapEvent::TransportUnit { id, .. } => packets.push(id),
            TapEvent::Qos(TapQosEvent::FrameLineage {
                units,
                missing_fragments,
                is_keyframe: true,
                ..
            }) => {
                assert_eq!(missing_fragments, 0);
                assert_eq!(units.len(), 1);
                pictures.push(units[0]);
            }
            _ => {}
        }
    }
    assert_eq!(packets.len(), 7);
    assert_eq!(pictures, [packets[0], packets[4], packets[6]]);
}

#[test]
fn vvc_configuration_includes_the_exact_previous_suffix_fu_train() {
    use codec_vvc::VvcNaluType;
    use rtp_formats::codec::vvc::{VvcFragment, VvcRtpPayload};
    let now = Instant::now();
    let mut engine = vvc_trace_engine(now, 64);
    let mut tap = MemoryTap::new();
    let nals = vtm_nals();
    let suffix = |start| {
        let nal = &nals[3];
        let data = nal.payload();
        let mid = data.len() / 2;
        VvcRtpPayload::Fragment(VvcFragment {
            start,
            end: !start,
            picture_end: false,
            fu_type: VvcNaluType::SuffixApsNut,
            layer_id: nal.header().nuh_layer_id,
            tid: nal.header().nuh_temporal_id_plus1,
            data: if start {
                data.slice(..mid)
            } else {
                data.slice(mid..)
            },
        })
    };
    // The prefix AP and both FU fragments contribute to the IDR, but only
    // the two fragments carry the suffix selected for the next picture.
    for packet in [
        vvc_trace_packet(
            123,
            65534,
            100,
            false,
            Some(0),
            VvcRtpPayload::Aggregation(nals[..7].to_vec()),
        ),
        vvc_trace_packet(123, 65535, 100, false, Some(7), suffix(true)),
        vvc_trace_packet(123, 0, 100, true, None, suffix(false)),
        vvc_trace_packet(
            123,
            1,
            200,
            true,
            Some(8),
            VvcRtpPayload::Aggregation(nals[7..10].to_vec()),
        ),
    ] {
        engine
            .process_inbound_track_packet(now, 0, false, packet, &mut tap)
            .unwrap();
    }
    assert!(engine.finish_ingest(now, &mut tap));
    let mut packets = Vec::new();
    let mut lineage = Vec::new();
    for (_, event) in tap.snapshot() {
        match event {
            TapEvent::TransportUnit { id, .. } => packets.push(id),
            TapEvent::Qos(TapQosEvent::FrameLineage {
                units,
                missing_fragments,
                ..
            }) => {
                assert_eq!(missing_fragments, 0);
                lineage.push(units);
            }
            _ => {}
        }
    }
    assert_eq!(packets.len(), 4);
    assert_eq!(lineage.len(), 4);
    assert_eq!(lineage[1].as_slice(), &packets[..3]);
    assert_eq!(lineage[2].as_slice(), &packets[1..]);
    assert_eq!(lineage[3].as_slice(), &packets[3..]);
}

#[test]
fn rtp_receive_wrap_and_reset_do_not_reopen_a_filled_gap() {
    use client_utils::tap::{NoopTap, TapRtpAdmission};
    use rtp_formats::{header::RtpHeaderBuilder, packet::RtpTrivialPacket};

    fn run(now: Instant, tap: &mut impl WireTap) -> Vec<(u64, u64, Bytes)> {
        let mut engine = aac_play_engine(now);
        for (seq, index) in [(u16::MAX, 0u8), (1, 2), (0, 1), (2, 3), (20_000, 4)] {
            let header = RtpHeaderBuilder::new(98.try_into().unwrap())
                .ssrc(123)
                .sequence_number(seq)
                .timestamp(u32::from(index) * 960)
                .marker(true)
                .build();
            let pkt = RtpTrivialPacket::new(header, vec![0, 16, 0, 8, index].into());
            engine
                .process_inbound_track_packet(now, 0, false, pkt.encode_to_bytes().unwrap(), tap)
                .unwrap();
        }
        assert!(engine.finish_ingest(now, tap));
        let mut frames = Vec::new();
        while let Some(event) = engine.step(now, tap).unwrap() {
            if let RtspClientEvent::MediaFrame(item) = event {
                let ts = item.frame.get_presentation_timestamp_ns();
                if let MediaFrame::Audio { payload, .. } = item.frame {
                    frames.push((item.frame_seq, ts, payload));
                }
            }
        }
        frames
    }
    let now = Instant::now();
    let mut tap = MemoryTap::new();
    let observed = run(now, &mut tap);
    assert_eq!(observed.len(), 5);
    assert_eq!(observed, run(now, &mut NoopTap));
    let events = tap.snapshot();
    let admissions = events
        .iter()
        .filter_map(|(_, event)| match event {
            TapEvent::Qos(TapQosEvent::RtpAdmission {
                source, decision, ..
            }) => Some((*source, *decision)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(admissions.len(), 5);
    let first = admissions[0].0;
    // This fixture installs its receiver without a DESCRIBE capture.
    assert!(first.negotiation.is_none());
    assert!(
        admissions[..4]
            .iter()
            .all(|(source, decision)| source.generation == Some(first.unit)
                && *decision == TapRtpAdmission::Accepted)
    );
    let (reset, decision) = admissions[4];
    assert_eq!(decision, TapRtpAdmission::Resynchronized);
    assert_eq!(reset.generation, Some(reset.unit));
    let gaps = events
        .iter()
        .filter_map(|(_, event)| match event {
            TapEvent::Qos(TapQosEvent::SequenceGap {
                source,
                expected_seq,
                actual_seq,
            }) => Some((*source, *expected_seq, *actual_seq)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(gaps, [(admissions[1].0, 0, 1)]);
}

#[test]
fn interleaved_aac_retains_aggregate_lineage_until_release_or_eof() {
    use rtp_formats::{header::RtpHeaderBuilder, packet::RtpTrivialPacket};

    let now = Instant::now();
    for eof in [false, true] {
        let mut engine = aac_play_engine(now);
        // The first packet supplies two AUs. Both wait for AU 0 while
        // more than two full generations of packet timestamps arrive.
        let mut tap = MemoryTap::new();
        let order = [1u8].into_iter().chain(3..=80).chain((!eof).then_some(0));
        for (seq, id) in order.enumerate() {
            let header = RtpHeaderBuilder::new(98.try_into().unwrap())
                .ssrc(123)
                .sequence_number(100 + seq as u16)
                .timestamp(u32::from(id) * 960)
                .marker(true)
                .build();
            let payload = if id == 1 {
                vec![0, 32, 0, 8, 0, 8, 1, 2]
            } else {
                vec![0, 16, 0, 8, id]
            };
            let raw = RtpTrivialPacket::new(header, payload.into())
                .encode_to_bytes()
                .unwrap();
            engine
                .process_inbound_track_packet(now, 0, false, raw, &mut tap)
                .unwrap();
        }
        if eof {
            assert!(engine.finish_ingest(now, &mut tap));
        }
        let events = tap.snapshot();
        let sources = events
            .iter()
            .filter_map(|(_, event)| match event {
                TapEvent::TransportUnit { id, .. } => Some(*id),
                _ => None,
            })
            .collect::<Vec<_>>();
        let mut delivered = Vec::new();
        while let Some(event) = engine.step(now, &mut tap).unwrap() {
            let RtspClientEvent::MediaFrame(item) = event else {
                continue;
            };
            let MediaFrame::Audio { payload, .. } = item.frame else {
                continue;
            };
            let id = payload[0];
            let index = match id {
                0 => sources.len() - 1,
                1 | 2 => 0,
                _ => usize::from(id) - 2,
            };
            let (units, missing) = events
                .iter()
                .find_map(|(_, e)| match e {
                    TapEvent::Qos(TapQosEvent::FrameLineage {
                        frame_seq,
                        units,
                        missing_fragments,
                        ..
                    }) if *frame_seq == item.frame_seq => Some((units, *missing_fragments)),
                    _ => None,
                })
                .unwrap();
            assert_eq!(units.as_slice(), &[sources[index]], "AU {id}");
            assert_eq!(missing, 0);
            delivered.push(id);
        }
        assert_eq!(delivered, (u8::from(eof)..=80).collect::<Vec<_>>());
    }
}

#[test]
fn receive_config_is_bound_to_the_committed_setup_and_the_original_description() {
    use client_utils::tap::{TapRtpCodec, TapRtpMapSource};
    use rtp_formats::payload_types::RtpAudioCodec;

    fn setup(tap: &mut impl WireTap, fail: bool) -> Vec<String> {
        let now = Instant::now();
        let mut engine = RtspClientEngine::new_play(
            RtspTargetUrl::parse("rtsp://127.0.0.1/live").unwrap(),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            RtspClientEngineConfig {
                send_options: false,
                ..Default::default()
            },
            ClockAnchor::new(now, UNIX_EPOCH),
            now,
        );
        let sdp = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=live\r\nt=0 0\r\n\
            m=audio 0 RTP/AVP 96\r\na=rtpmap:96 opus/44100/2\r\n\
            m=audio 0 RTP/AVP 110 96 96\r\na=rtpmap:110 opus/8000/2\r\n\
            a=rtpmap:96 opus/48000/2\r\na=fmtp:96 stereo=1\r\na=control:audio\r\n\
            a=rtpmap:96 oPuS/48000/2\r\na=fmtp:96 stereo=1\r\n\
            m=video 0 RTP/AVP 96\r\na=control:video\r\na=rtpmap:96 VP8/90000\r\n\
            m=audio 0 RTP/AVP 0\r\na=control:pcmu\r\n";
        engine.step(now, tap).unwrap();
        drain_client_messages(&mut engine, now);
        let describe = RtspResponse::builder(RtspStatus::OK)
            .header(RtspHeader::CSeq, "1")
            .unwrap()
            .body(rtsp_formats::header::ContentType::Sdp, sdp.to_owned())
            .build()
            .unwrap();
        engine.feed_inbound(now, &encode_server_msg(RtspMessage::Response(describe)));
        engine.step(now, tap).unwrap();
        let mut selected = Vec::new();
        for index in 0..3 {
            drain_client_messages(&mut engine, now);
            let transport = if fail {
                "RTP/AVP;unicast;server_port=6000-6001".to_owned()
            } else {
                format!(
                    "RTP/AVP/TCP;unicast;interleaved={}-{}",
                    index * 2,
                    index * 2 + 1
                )
            };
            let response = RtspResponse::builder(RtspStatus::OK)
                .header(RtspHeader::CSeq, (index + 2).to_string())
                .unwrap()
                .header(RtspHeader::Session, "s1")
                .unwrap()
                .header(RtspHeader::Transport, transport)
                .unwrap()
                .build()
                .unwrap();
            engine.feed_inbound(now, &encode_server_msg(RtspMessage::Response(response)));
            let result = engine.step(now, tap);
            if fail {
                assert!(matches!(
                    result,
                    Err(RtspClientError::UnsupportedTransport { .. })
                ));
                assert!(engine.tracks.is_empty());
                break;
            }
            let Some(RtspClientEvent::TrackSetupCompleted {
                track_index,
                encoding_name,
                ..
            }) = result.unwrap()
            else {
                panic!("expected committed SETUP")
            };
            assert_eq!(track_index, index);
            selected.push(encoding_name);
        }
        selected
    }

    let mut tap = MemoryTap::new();
    assert!(setup(&mut tap, true).is_empty());
    let selected = setup(&mut tap, false);
    assert_eq!(selected, setup(&mut NoopTap, false));
    assert_eq!(selected, setup(&mut tap, false));
    let mut descriptions = Vec::new();
    let mut installed = Vec::new();
    for (_, event) in tap.snapshot() {
        match event {
            TapEvent::Signaling(TapSignalingEvent::Sdp {
                negotiation: Some(id),
                ..
            }) => {
                assert!(!descriptions.contains(&id));
                descriptions.push(id);
            }
            TapEvent::Qos(TapQosEvent::RtpTrackConfigured(config)) => {
                assert_eq!(Some(&config.negotiation), descriptions.last());
                installed.push(config);
            }
            _ => {}
        }
    }
    assert_eq!(descriptions.len(), 3);
    assert_eq!(installed.len(), 6);
    for (tracks, id) in installed.as_chunks::<3>().0.iter().zip(&descriptions[1..]) {
        let [audio, video, static_audio] = tracks;
        for (index, track) in tracks.iter().enumerate() {
            assert_eq!((track.negotiation, track.track_key), (*id, index as u64));
            assert_eq!(track.media_index, index + 1);
            assert!(track.rtx.is_none());
        }
        assert_eq!(audio.primary.payload_type, 96);
        assert_eq!(audio.primary.format_index, 1);
        assert_eq!(audio.primary.rtpmap, TapRtpMapSource::Attribute(4));
        assert_eq!(audio.primary.fmtp_index, Some(5));
        assert_eq!(
            audio.codec,
            TapRtpCodec::Audio(RtpAudioCodec::Opus.as_sdp_name())
        );
        assert_eq!((audio.clock_rate, audio.channels), (48_000, Some(2)));
        assert!(audio.initial_config);
        assert_eq!(video.primary.payload_type, 96);
        assert_eq!(video.primary.rtpmap, TapRtpMapSource::Attribute(1));
        assert_eq!(video.primary.fmtp_index, None);
        assert_eq!(video.codec, TapRtpCodec::Video("VP8"));
        assert!(!video.initial_config);
        assert_eq!(static_audio.primary.payload_type, 0);
        assert_eq!(static_audio.primary.rtpmap, TapRtpMapSource::Static);
        assert_eq!(
            (static_audio.clock_rate, static_audio.channels),
            (8_000, Some(1))
        );
        assert!(static_audio.initial_config);
    }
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
    let RtspMessage::Request(play) = &msgs[0] else {
        panic!("expected PLAY request");
    };
    assert_eq!(
        play.headers()
            .get_unique(RtspHeader::Session)
            .map(String::as_str),
        Some("sess-abc")
    );
    let play_ok = RtspResponse::builder(RtspStatus::OK)
        .header(RtspHeader::CSeq, "5")
        .unwrap()
        .header(RtspHeader::Session, "sess-abc")
        .unwrap()
        .build()
        .unwrap();
    engine.feed_inbound(t0, &encode_server_msg(RtspMessage::Response(play_ok)));
    let ev = engine.step(t0, &mut tap).unwrap();
    assert!(!format!("{engine:?} {ev:#?}").contains("sess-abc"));
    assert!(matches!(
        ev,
        Some(RtspClientEvent::PlayStarted {
            tracks_count: 1,
            session_established: true,
        })
    ));

    for channel in [0, 1, 99] {
        let wire = encode_server_msg(RtspMessage::Interleaved(
            RtspInterleavedPacket::try_new(channel, Bytes::from_static(b"PRIVATE")).unwrap(),
        ));
        engine.feed_inbound(t0, &wire);
        assert!(engine.step(t0, &mut tap).unwrap().is_none());
    }
    assert_eq!(engine.rtp_packets_received, 0);
    assert_eq!(engine.unknown_channels.total(), 1);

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
    server_egress.begin_frame(kf).unwrap();
    let pkts = server_egress.take_transport_batch().unwrap().packets;
    assert!(!server_egress.has_pending());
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
    let config = events
        .iter()
        .find_map(|(_, e)| match e {
            TapEvent::Qos(TapQosEvent::RtpTrackConfigured(config)) => Some(config),
            _ => None,
        })
        .unwrap();
    assert_eq!(config.track_key, 0);
    assert!(events.iter().any(|(_, e)| matches!(
        e,
        TapEvent::Qos(TapQosEvent::SequenceGap {
            source,
            ..
        }) if source.negotiation == Some(config.negotiation) && source.track_key == config.track_key
    )));
    let kf_lineage = events
        .iter()
        .find_map(|(_, e)| match e {
            TapEvent::Qos(TapQosEvent::FrameLineage {
                source: None,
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
    let msgs = drain_client_messages(&mut engine, t0);
    let [RtspMessage::Request(record)] = msgs.as_slice() else {
        panic!("expected RECORD request");
    };
    assert_eq!(
        record
            .headers()
            .get_unique(RtspHeader::Session)
            .map(String::as_str),
        Some("pub-sess")
    );

    let record_ok = RtspResponse::builder(RtspStatus::OK)
        .header(RtspHeader::CSeq, "4")
        .unwrap()
        .header(RtspHeader::Session, "pub-sess")
        .unwrap()
        .build()
        .unwrap();
    engine.feed_inbound(t0, &encode_server_msg(RtspMessage::Response(record_ok)));
    let ev = engine.step(t0, &mut tap).unwrap();
    assert!(!format!("{engine:#?} {ev:?}").contains("pub-sess"));
    assert!(matches!(
        ev,
        Some(RtspClientEvent::PublishStarted {
            session_established: true,
            ..
        })
    ));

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

    // 4. Server sends RFC 3550 compound RTCP PLI on channel 1 -> engine emits KeyFrameRequested!
    let pli = RtcpCompoundPacket::builder()
        .packet(RtcpPacket::ReceiverReport(
            rtp_formats::rtcp::receiver_report::RtcpReceiverReport::builder()
                .ssrc(0x1111_2222)
                .build(),
        ))
        .packet(RtcpPacket::SourceDescription(
            rtp_formats::rtcp::sdes::RtcpSourceDescriptionPacket::builder()
                .cname(0x1111_2222, "rtsp-server".to_string())
                .unwrap()
                .build()
                .unwrap(),
        ))
        .packet(RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Pli(
            RtcpPliPacket::new(0x1111_2222, engine.config.base_local_ssrc),
        )))
        .build()
        .unwrap();
    let pli_msg = RtspMessage::Interleaved(
        RtspInterleavedPacket::try_new(1, pli.encode_to_bytes().unwrap()).unwrap(),
    );
    engine.feed_inbound(t0, &encode_server_msg(pli_msg));
    let ev = engine.step(t0, &mut tap).unwrap();
    assert!(matches!(ev, Some(RtspClientEvent::KeyFrameRequested)));
}

pub(crate) fn recording_engine(
    now: Instant,
    udp: bool,
    audio: Option<codec_common::audio::AudioConfig>,
) -> RtspClientEngine {
    let tracks = RtspPublishTracks::new(Some(VideoConfig::Vp8(Vp8VideoConfig::default())), audio);
    let mut engine = RtspClientEngine::new_publish(
        RtspTargetUrl::parse("rtsp://127.0.0.1/live/batches").unwrap(),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        &tracks,
        RtspClientEngineConfig {
            rtp_mtu: 300,
            transport: if udp {
                RtspTransportPreference::UdpUnicast
            } else {
                RtspTransportPreference::TcpInterleaved
            },
            ..Default::default()
        },
        ClockAnchor::new(now, UNIX_EPOCH),
        now,
    )
    .unwrap();
    let mut tap = MemoryTap::new();
    for index in 0..engine.presentation().unwrap().tracks.len() {
        let channel = 2 * index as u16;
        let transport = if udp {
            let local = 50000 + channel;
            let remote = 51000 + channel;
            engine.staged_udp_ports.insert(
                index,
                UdpOffer {
                    rtp: (Ipv4Addr::LOCALHOST, local).into(),
                    rtcp: (Ipv4Addr::LOCALHOST, local + 1).into(),
                    rtcp_mux: false,
                },
            );
            format!(
                "RTP/AVP;unicast;server_port={remote}-{};mode=RECORD",
                remote + 1
            )
        } else {
            format!(
                "RTP/AVP/TCP;unicast;interleaved={channel}-{};mode=RECORD",
                channel + 1
            )
        };
        let setup = RtspResponse::builder(RtspStatus::OK)
            .header(RtspHeader::Transport, transport)
            .unwrap()
            .build()
            .unwrap();
        engine
            .commit_track_setup(now, index, &setup, &mut NoopTap)
            .unwrap();
        engine.phase = RtspClientPhase::Recording;
        assert!(matches!(
            engine.step(now, &mut tap).unwrap(),
            Some(RtspClientEvent::TrackSetupCompleted { .. })
        ));
    }
    engine
}

fn recording_video(ms: u64, size: usize) -> MediaFrame {
    let mut raw = vec![0x10, 0, 0, 0x9d, 1, 0x2a, 0x40, 1, 0xf0, 0];
    raw.resize(size, 0x77);
    MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::VP8,
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_ms(ms),
        ),
        payload: VideoFrameUnit::Vp8 {
            frame: Bytes::from(raw),
        },
    }
}

const FEEDBACK_SSRC: u32 = 0x12345678;

fn recording_feedback(feedback: RtcpPacket) -> Bytes {
    use rtp_formats::rtcp::{
        receiver_report::RtcpReceiverReport, sdes::RtcpSourceDescriptionPacket,
    };

    RtcpCompoundPacket::builder()
        .packet(RtcpPacket::ReceiverReport(
            RtcpReceiverReport::builder().ssrc(FEEDBACK_SSRC).build(),
        ))
        .packet(RtcpPacket::SourceDescription(
            RtcpSourceDescriptionPacket::builder()
                .cname(FEEDBACK_SSRC, "rtsp-server".to_owned())
                .unwrap()
                .build()
                .unwrap(),
        ))
        .packet(feedback)
        .build()
        .unwrap()
        .encode_to_bytes()
        .unwrap()
}

fn recording_nack(packet: &rtp_formats::packet::RtpTrivialPacket) -> Bytes {
    use rtp_formats::rtcp::feedback::{NackEntry, RtcpNackPacket};

    recording_feedback(RtcpPacket::TransportFeedback(RtcpFeedbackPacket::Nack(
        RtcpNackPacket::new(
            FEEDBACK_SSRC,
            packet.header.ssrc,
            NackEntry::from_sequence_numbers(&[packet.header.sequence_number]),
        ),
    )))
}

#[test]
fn recording_feedback_targets_only_the_local_video_sender() {
    use codec_common::audio::{AudioConfig, G711Config, G711Law};
    use rtp_formats::rtcp::feedback::{FirEntry, RtcpFirPacket};

    let now = Instant::now();
    let config = AudioConfig::G711(G711Config::try_new(G711Law::MuLaw, 8000, 1).unwrap());
    let mut engine = recording_engine(now, false, Some(config));
    let mut tap = MemoryTap::new();
    let reports = engine.track_reports();
    let index = |media| {
        reports
            .iter()
            .position(|track| track.media_type == media)
            .unwrap()
    };
    let video_index = index(SDPMediaType::Video);
    let audio_index = index(SDPMediaType::Audio);
    let video = engine.tracks[video_index].rtp_engine.local_ssrc();
    let audio = engine.tracks[audio_index].rtp_engine.local_ssrc();
    let other = video.wrapping_add(40);
    let pli = |target| RtcpFeedbackPacket::Pli(RtcpPliPacket::new(FEEDBACK_SSRC, target));
    let fir = |targets: &[u32]| {
        RtcpFeedbackPacket::Fir(RtcpFirPacket::new(
            FEEDBACK_SSRC,
            0,
            targets
                .iter()
                .map(|&ssrc| FirEntry { ssrc, seq_nr: 1 })
                .collect(),
        ))
    };
    for (track, feedback, expected) in [
        (video_index, pli(other), false),
        (video_index, fir(&[other]), false),
        (audio_index, pli(audio), false),
        (audio_index, fir(&[video]), false),
        (video_index, pli(video), true),
        (video_index, fir(&[other, video]), true),
        (video_index, fir(&[video, other]), true),
    ] {
        let raw = recording_feedback(RtcpPacket::PayloadFeedback(feedback));
        engine
            .process_inbound_track_packet(now, track, true, raw, &mut tap)
            .unwrap();
        let event = engine.step(now, &mut tap).unwrap();
        if expected {
            assert!(matches!(event, Some(RtspClientEvent::KeyFrameRequested)));
        } else {
            assert!(
                event.is_none(),
                "unrelated RTCP feedback triggered {event:?}"
            );
        }
        assert!(engine.step(now, &mut tap).unwrap().is_none());
    }
    // Every feedback entry remains observable, including unrelated targets.
    assert_eq!(
        tap.snapshot()
            .iter()
            .filter(|(_, e)| matches!(
                e,
                TapEvent::Qos(TapQosEvent::Feedback {
                    direction: TapDir::Rx,
                    ..
                })
            ))
            .count(),
        9
    );

    let mut play = SyncPlayback::new();
    let receiver = play.engine.tracks[0].rtp_engine.local_ssrc();
    for feedback in [pli(receiver), fir(&[receiver])] {
        let raw = recording_feedback(RtcpPacket::PayloadFeedback(feedback));
        play.engine
            .process_inbound_track_packet(play.now, 0, true, raw, &mut tap)
            .unwrap();
    }
    assert!(
        !play
            .engine
            .events
            .iter()
            .any(|event| matches!(event, RtspClientEvent::KeyFrameRequested))
    );
}

#[test]
fn tcp_record_crosses_whole_packets_and_control_bytes_before_confirming_repairs() {
    use rtp_formats::packet::RtpTrivialPacket;
    use wire_codec::WireDecode;

    let start = Instant::now();
    let mut engine = recording_engine(start, false, None);
    let mut tap = MemoryTap::new();
    engine
        .push_media_frame(start, recording_video(0, 700), &mut tap)
        .unwrap();
    let mut raw = BytesMut::from(engine.out_buf());
    let mut packets = Vec::new();
    while let Some(RtspMessage::Interleaved(frame)) =
        RtspMessageFramed::default().decode(&mut raw).unwrap()
    {
        let end = engine.out_buf().len() - raw.len();
        packets.push((
            end,
            RtpTrivialPacket::decode_exact(frame.into_payload()).unwrap(),
        ));
    }
    assert_eq!(packets.len(), 3);
    assert!(raw.is_empty());
    let (first_end, first) = &packets[0];
    let nack = recording_nack(first);

    let partial = start + Duration::from_millis(1);
    engine.on_outbound_written(partial, 0);
    assert_eq!(engine.pending_write_since, Some(start));
    engine.on_outbound_written(partial, first_end - 1);
    let queued = engine.out_buf().len();
    engine
        .process_inbound_track_packet(partial, 0, true, nack.clone(), &mut tap)
        .unwrap();
    assert_eq!(
        engine.out_buf().len(),
        queued,
        "no NACK repair before the first write"
    );
    assert_eq!(engine.rtp_packets_sent(), 0);
    assert_eq!(
        engine.tracks[0]
            .rtp_engine
            .inspect_outbound(partial)
            .history_buffered_pkts,
        0
    );

    let sent = start + Duration::from_millis(7);
    engine.on_outbound_written(sent, queued - 1);
    let snapshot = engine.tracks[0].rtp_engine.inspect_outbound(sent);
    assert_eq!(snapshot.packets_tx, 2);
    assert_eq!(snapshot.history_buffered_pkts, 2);
    assert_eq!(
        snapshot.bytes_tx,
        (first.encoded_len() + packets[1].1.encoded_len()) as u64
    );
    assert_eq!(engine.frames_published(), 0);
    assert_eq!(
        engine.poll_timeout(),
        Some(sent),
        "initial SR is due on the real write"
    );

    engine.send_keepalive(sent, &mut tap).unwrap();
    let before_repair = engine.out_buf().len();
    engine
        .process_inbound_track_packet(sent, 0, true, nack, &mut tap)
        .unwrap();
    assert_eq!(engine.out_buf().len(), before_repair + first_end);
    engine.on_outbound_written(sent, engine.out_buf().len() - 1);
    assert_eq!(engine.frames_published(), 1);
    let snapshot = engine.tracks[0].rtp_engine.inspect_outbound(sent);
    assert_eq!((snapshot.packets_tx, snapshot.retransmitted_pkts), (3, 0));
    let repaired = start + Duration::from_millis(12);
    engine.on_outbound_written(repaired, 1);
    let snapshot = engine.tracks[0].rtp_engine.inspect_outbound(repaired);
    assert_eq!((snapshot.packets_tx, snapshot.retransmitted_pkts), (4, 1));
    assert_eq!(snapshot.history_buffered_pkts, 3);
    assert_eq!(engine.rtp_packets_sent(), 4);
    assert_eq!(engine.frames_published(), 1);
    assert!(!engine.has_pending_outbound());
}

#[test]
fn blocked_udp_repairs_are_bounded_and_leave_room_for_rtcp() {
    use rtp_formats::packet::RtpTrivialPacket;
    use wire_codec::WireDecode;

    let now = Instant::now();
    let mut engine = recording_engine(now, true, None);
    let mut tap = client_utils::tap::NoopTap;
    engine
        .push_media_frame(now, recording_video(0, 70), &mut tap)
        .unwrap();
    let packet =
        RtpTrivialPacket::decode_exact(engine.pop_outbound_udp(now).unwrap().payload).unwrap();
    let nack = recording_nack(&packet);
    for _ in 0..egress::MAX_PACKETS - RtpEgressTrackEngine::TRANSPORT_BATCH_PACKETS {
        engine
            .handle_udp_datagram(now, 0, true, &nack, &mut tap)
            .unwrap();
    }
    assert!(matches!(
        engine.handle_udp_datagram(now, 0, true, &nack, &mut tap),
        Err(RtspClientError::OutputLimit)
    ));
    engine.handle_timeout(now, 1.0, &mut tap).unwrap();
    assert!(engine.tracks[0].report_pending);
    engine.initiate_teardown(now, &mut tap).unwrap();
    let bye = engine.pop_outbound_udp(now).unwrap();
    assert!(bye.is_rtcp);
    assert!(!engine.has_pending_udp());
    let snapshot = engine.tracks[0].rtp_engine.inspect_outbound(now);
    assert_eq!((snapshot.packets_tx, snapshot.retransmitted_pkts), (1, 0));
    assert_eq!(snapshot.history_buffered_pkts, 1);
}

#[test]
fn teardown_refuses_partial_tcp_then_ignores_late_feedback_and_media_timers() {
    use rtp_formats::packet::RtpTrivialPacket;
    use wire_codec::WireDecode;

    let now = Instant::now();
    let mut engine = recording_engine(now, false, None);
    engine.session_id = Some("test-session".into());
    let mut tap = MemoryTap::new();
    engine
        .push_media_frame(now, recording_video(0, 20_000), &mut tap)
        .unwrap();
    let mut raw = BytesMut::from(engine.out_buf());
    let Some(RtspMessage::Interleaved(first)) =
        RtspMessageFramed::default().decode(&mut raw).unwrap()
    else {
        panic!("expected RTP")
    };
    let first = RtpTrivialPacket::decode_exact(first.into_payload()).unwrap();
    engine.on_outbound_written(now, 2);
    let remaining = Bytes::copy_from_slice(engine.out_buf());
    assert!(matches!(
        engine.initiate_teardown(now, &mut tap),
        Err(RtspClientError::PendingTcpOutput)
    ));
    assert_eq!(engine.phase(), RtspClientPhase::Recording);
    assert_eq!(engine.out_buf(), &remaining[..]);
    assert!(engine.has_pending_sample());
    assert_eq!(engine.rtp_packets_sent(), 0);

    engine.on_outbound_written(now, remaining.len());
    let sent = engine.rtp_packets_sent();
    assert!(sent > 0);
    engine.initiate_teardown(now, &mut tap).unwrap();
    assert!(!engine.has_pending_sample());
    let messages = drain_client_messages(&mut engine, now);
    let [RtspMessage::Interleaved(bye), RtspMessage::Request(request)] = messages.as_slice() else {
        panic!("expected a BYE followed by TEARDOWN")
    };
    assert_eq!(request.method(), RtspMethod::TearDown);
    let compound = RtcpCompoundPacket::decode_exact(&bye.payload()[..]).unwrap();
    let RtcpPacket::SenderReport(sr) = &compound.packets()[0] else {
        panic!("expected SR")
    };
    assert_eq!(u64::from(sr.sender_info.sender_packet_count), sent);
    assert!(matches!(
        compound.packets().last(),
        Some(RtcpPacket::Bye(_))
    ));
    assert_eq!(
        engine.poll_timeout(),
        Some(now + engine.config.read_timeout)
    );

    let late = now + Duration::from_secs(10);
    let nack = RtspMessage::Interleaved(
        RtspInterleavedPacket::try_new(1, recording_nack(&first)).unwrap(),
    );
    engine.feed_inbound(late, &encode_server_msg(nack));
    assert!(engine.step(late, &mut tap).unwrap().is_none());
    assert!(
        engine
            .handle_timeout(late, 1.0, &mut tap)
            .unwrap()
            .is_none()
    );
    assert!(
        !engine.has_pending_outbound(),
        "no RTP repair or periodic RTCP after BYE"
    );
    assert_eq!(
        engine.poll_timeout(),
        Some(late + engine.config.read_timeout)
    );
    let read_idle = late + engine.config.read_timeout;
    assert_eq!(
        engine.handle_timeout(read_idle, 1.0, &mut tap).unwrap(),
        Some(RtspClientTimeout::ReadIdle)
    );
}

#[test]
fn zero_io_timeouts_disable_stall_watchdogs_while_teardown_still_has_a_driver_budget() {
    let start = Instant::now();
    let mut engine = recording_engine(start, false, None);
    engine.session_id = Some("test-session".into());
    engine.config.write_timeout = Duration::ZERO;
    engine.config.read_timeout = Duration::ZERO;
    let mut tap = MemoryTap::new();
    engine.initiate_teardown(start, &mut tap).unwrap();
    assert!(engine.has_pending_outbound());
    assert_eq!(engine.poll_timeout(), None);
    let late = start + Duration::from_secs(90);
    assert_eq!(engine.handle_timeout(late, 1.0, &mut tap).unwrap(), None);
}

#[test]
fn udp_stop_discards_unsent_media_and_report_before_committing_bye() {
    use rtp_formats::packet::RtpTrivialPacket;
    use wire_codec::WireDecode;

    let start = Instant::now();
    let mut engine = recording_engine(start, true, None);
    engine.session_id = Some("test-session".into());
    let mut tap = MemoryTap::new();
    engine
        .push_media_frame(start, recording_video(0, 700), &mut tap)
        .unwrap();
    let now = start + Duration::from_millis(9);
    let first =
        RtpTrivialPacket::decode_exact(engine.pop_outbound_udp(now).unwrap().payload).unwrap();
    assert!(!engine.pending_udp().unwrap().is_rtcp);
    assert_eq!(engine.poll_timeout(), Some(now));
    engine.handle_timeout(now, 1.0, &mut tap).unwrap();
    assert!(engine.tracks[0].report_pending);
    assert_eq!(engine.rtp_packets_sent(), 1);
    assert_eq!(engine.frames_published(), 0);

    engine.initiate_teardown(now, &mut tap).unwrap();
    let bye = engine.pending_udp().unwrap();
    assert!(bye.is_rtcp);
    let compound = RtcpCompoundPacket::decode_exact(&bye.payload[..]).unwrap();
    let [
        RtcpPacket::SenderReport(sr),
        RtcpPacket::SourceDescription(_),
        RtcpPacket::Bye(_),
    ] = compound.packets()
    else {
        panic!("expected final SR + SDES + BYE")
    };
    assert_eq!(sr.sender_info.sender_packet_count, 1);
    assert_eq!(
        sr.sender_info.sender_octet_count,
        first.payload.len() as u32
    );
    assert_eq!(
        engine.tracks[0]
            .rtp_engine
            .inspect_outbound(now)
            .sr_tx_count,
        0
    );
    engine.pop_outbound_udp(now).unwrap();
    assert_eq!(engine.phase(), RtspClientPhase::WaitingTeardown);
    engine
        .handle_udp_datagram(now, 0, true, &recording_nack(&first), &mut tap)
        .unwrap();
    assert!(!engine.has_pending_udp());
    let snap = engine.tracks[0].rtp_engine.inspect_outbound(now);
    assert_eq!(
        (
            snap.packets_tx,
            snap.history_buffered_pkts,
            snap.sr_tx_count
        ),
        (1, 1, 1)
    );
    assert_eq!(engine.frames_published(), 0);
}

#[test]
fn first_sender_reports_project_a_shared_media_clock_across_delayed_writes_and_batches() {
    use codec_common::audio::{
        AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, G711Config, G711Law,
        SampleFormat, SampleRate,
    };
    use rtp_formats::{packet::RtpTrivialPacket, rtcp::simple_ntp::SimpleNtp};
    use wire_codec::WireDecode;

    let start = Instant::now();
    let audio = AudioConfig::G711(G711Config::try_new(G711Law::MuLaw, 8000, 1).unwrap());
    let mut engine = recording_engine(start, false, Some(audio));
    let mut tap = MemoryTap::new();
    engine
        .push_media_frame(start, recording_video(0, 90), &mut tap)
        .unwrap();
    let video_written = start + Duration::from_millis(10);
    let RtspMessage::Interleaved(video) =
        drain_client_messages(&mut engine, video_written).remove(0)
    else {
        panic!("video RTP")
    };
    let video = RtpTrivialPacket::decode_exact(video.into_payload()).unwrap();
    assert_eq!(engine.poll_timeout(), Some(video_written));

    // 20 ms media phase, 80 ms input delay, 100 ms until the first audio write.
    // The multi-batch PCMU sample advances its RTP timestamp within the frame.
    let audio = MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::G711MULawLogarithmicPCM,
            FrameType::CodedFrames,
            SampleRate::Hz8000,
            SampleFormat::U8,
            ChannelLayout::Mono,
            20_000_000,
        ),
        payload: Bytes::from(vec![0xff; 12_000]),
    };
    engine
        .push_media_frame(start + Duration::from_millis(80), audio, &mut tap)
        .unwrap();
    assert!(engine.has_pending_sample());
    let audio_written = start + Duration::from_millis(100);
    let mut audio_packets = drain_client_messages(&mut engine, audio_written);
    while engine.has_pending_sample() {
        engine.resume_egress(audio_written, &mut tap).unwrap();
        audio_packets.extend(drain_client_messages(&mut engine, audio_written));
    }
    let RtspMessage::Interleaved(first) = &audio_packets[0] else {
        panic!("audio RTP")
    };
    let audio = RtpTrivialPacket::decode_exact(first.payload().clone()).unwrap();
    let report_at = start + Duration::from_millis(125);
    engine.handle_timeout(report_at, 1.0, &mut tap).unwrap();
    let queued = engine.out_buf().len();
    engine.handle_timeout(report_at, 1.0, &mut tap).unwrap();
    assert_eq!(
        engine.out_buf().len(),
        queued,
        "never prepare duplicate reports while blocked"
    );
    for track in &engine.tracks {
        assert_eq!(track.rtp_engine.inspect_outbound(report_at).sr_tx_count, 0);
    }

    let sent = start + Duration::from_millis(140);
    let reports = drain_client_messages(&mut engine, sent);
    assert_eq!(reports.len(), 2);
    let expected_ntp = SimpleNtp::from(UNIX_EPOCH + Duration::from_millis(125));
    for (report, (primary, ticks, count)) in reports
        .into_iter()
        .zip([(audio, 840, audio_packets.len() as u32), (video, 11250, 1)])
    {
        let RtspMessage::Interleaved(report) = report else {
            panic!("expected interleaved SR")
        };
        let compound = RtcpCompoundPacket::decode_exact(report.into_payload()).unwrap();
        let [
            RtcpPacket::SenderReport(sr),
            RtcpPacket::SourceDescription(sdes),
        ] = compound.packets()
        else {
            panic!("expected SR + SDES")
        };
        assert_eq!(sr.sender_ssrc, primary.header.ssrc);
        assert_eq!(
            sdes.get_cname_of(sr.sender_ssrc).as_deref(),
            Some(engine.cname.as_str())
        );
        assert_eq!(sr.sender_info.sender_packet_count, count);
        assert_eq!(
            u64::from(sr.sender_info.ntp_timestamp),
            u64::from(expected_ntp)
        );
        assert_eq!(
            sr.sender_info
                .rtp_timestamp
                .wrapping_sub(primary.header.timestamp),
            ticks
        );
    }
    for track in &engine.tracks {
        assert_eq!(track.rtp_engine.inspect_outbound(sent).sr_tx_count, 1);
    }
}

#[test]
fn publish_batches_wait_for_writes_and_keep_one_lineage_and_clock_per_frame() {
    use rtp_formats::packet::RtpTrivialPacket;
    use wire_codec::WireDecode;

    let now = Instant::now();
    for udp in [false, true] {
        let mut engine = recording_engine(now, udp, None);
        let mut tap = MemoryTap::new();
        engine
            .push_media_frame(now, recording_video(40, 20_000), &mut tap)
            .unwrap();
        assert!(engine.has_pending_sample());
        assert!(matches!(
            engine.push_media_frame(now, recording_video(80, 30), &mut tap),
            Err(RtspClientError::RtpAdapter(
                rtp_adapter::errors::RtpAdapterError::PendingSample
            ))
        ));
        let mut packets = Vec::new();
        let mut batches = 0;
        loop {
            let before = packets.len();
            let sent = engine.rtp_packets_sent();
            assert_eq!(sent, before as u64, "queued RTP is not a successful write");
            let snapshot = engine.tracks[0].rtp_engine.inspect_outbound(now);
            assert_eq!(snapshot.packets_tx, sent);
            assert_eq!(snapshot.history_buffered_pkts as u64, sent);
            assert_eq!(engine.frames_published(), 0);
            assert!(!engine.can_resume_egress());
            if udp {
                let first = engine.pop_outbound_udp(now).unwrap();
                packets.push(RtpTrivialPacket::decode_exact(first.payload).unwrap());
                engine.resume_egress(now, &mut tap).unwrap();
                assert_eq!(engine.rtp_packets_sent(), sent + 1);
                while let Some(datagram) = engine.pop_outbound_udp(now) {
                    packets.push(RtpTrivialPacket::decode_exact(datagram.payload).unwrap());
                }
            } else {
                let mut raw = BytesMut::from(engine.out_buf());
                engine.on_outbound_written(now, 2);
                engine.resume_egress(now, &mut tap).unwrap();
                assert_eq!(engine.rtp_packets_sent(), sent);
                assert_eq!(engine.out_buf(), &raw[2..]);
                engine.on_outbound_written(now, raw.len() - 2);
                while let Some(RtspMessage::Interleaved(data)) =
                    RtspMessageFramed::default().decode(&mut raw).unwrap()
                {
                    packets.push(RtpTrivialPacket::decode_exact(data.into_payload()).unwrap());
                }
                assert!(raw.is_empty());
            }
            batches += 1;
            assert!((1..=32).contains(&(packets.len() - before)));
            if !engine.has_pending_sample() {
                break;
            }
            assert_eq!(engine.frames_published(), 0);
            assert!(engine.can_resume_egress());
            if batches == 1 {
                let pli = recording_feedback(RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Pli(
                    RtcpPliPacket::new(FEEDBACK_SSRC, engine.config.base_local_ssrc),
                )));
                engine
                    .process_inbound_track_packet(now, 0, true, pli, &mut tap)
                    .unwrap();
                assert!(matches!(
                    engine.step(now, &mut tap).unwrap(),
                    Some(RtspClientEvent::KeyFrameRequested)
                ));
            }
            engine.resume_egress(now, &mut tap).unwrap();
        }
        assert!(batches >= 3);
        assert_eq!(engine.frames_published(), 1);
        assert_eq!(engine.rtp_packets_sent(), packets.len() as u64);
        let first = &packets[0].header;
        for (i, p) in packets.iter().enumerate() {
            assert_eq!(p.header.timestamp, first.timestamp);
            assert_eq!(
                p.header.sequence_number,
                first.sequence_number.wrapping_add(i as u16)
            );
            assert_eq!(p.header.marker, i + 1 == packets.len());
        }
        let lineage: Vec<_> = tap
            .snapshot()
            .into_iter()
            .filter_map(|(_, event)| match event {
                TapEvent::Qos(TapQosEvent::FrameLineage { units, .. }) => Some(units.len()),
                _ => None,
            })
            .collect();
        assert_eq!(lineage, [packets.len()]);
        engine
            .push_media_frame(now, recording_video(80, 30), &mut tap)
            .unwrap();
        let next = if udp {
            engine.pop_outbound_udp(now).unwrap().payload
        } else {
            let RtspMessage::Interleaved(packet) =
                drain_client_messages(&mut engine, now).remove(0)
            else {
                panic!()
            };
            packet.into_payload()
        };
        let next = RtpTrivialPacket::decode_exact(next).unwrap();
        assert_eq!(next.header.timestamp.wrapping_sub(first.timestamp), 3600);
        assert_eq!(
            next.header.sequence_number,
            first.sequence_number.wrapping_add(packets.len() as u16)
        );
    }
}

#[test]
fn truncated_interleaved_frame_is_an_error_at_tcp_eof() {
    let now = Instant::now();
    let mut engine = RtspClientEngine::new_play(
        RtspTargetUrl::parse("rtsp://127.0.0.1/live/cam").unwrap(),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        Default::default(),
        ClockAnchor::now(),
        now,
    );
    engine.phase = RtspClientPhase::Playing;
    engine.finish_play_input().unwrap();
    engine.feed_inbound(now, b"$\x00\x00\x04ab");
    assert!(engine.step(now, &mut MemoryTap::new()).unwrap().is_none());
    assert!(matches!(
        engine.finish_play_input(),
        Err(RtspClientError::UnexpectedEof(_))
    ));
}

#[test]
fn unrepresentable_write_and_session_timeouts_do_not_panic() {
    let now = Instant::now();
    let mut engine = RtspClientEngine::new_play(
        RtspTargetUrl::parse("rtsp://127.0.0.1/live/cam").unwrap(),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        RtspClientEngineConfig {
            read_timeout: Duration::MAX,
            write_timeout: Duration::MAX,
            ..Default::default()
        },
        ClockAnchor::new(now, UNIX_EPOCH),
        now,
    );
    let mut tap = MemoryTap::new();
    engine.step(now, &mut tap).unwrap();
    let reqs = drain_client_messages(&mut engine, now);
    let cseq = match &reqs[0] {
        RtspMessage::Request(r) => r.headers().get_unique(RtspHeader::CSeq).unwrap().to_owned(),
        _ => panic!(),
    };
    engine.pending_write_since = Some(now);
    assert_eq!(engine.poll_timeout(), None);
    assert_eq!(engine.handle_timeout(now, 1.0, &mut tap).unwrap(), None);

    // Feed a PLAY 200 OK with an extreme Session timeout value.
    engine.phase = RtspClientPhase::WaitingPlay;
    let resp = format!(
        "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: abc;timeout=18446744073709551615\r\n\r\n"
    );
    engine.feed_inbound(now, resp.as_bytes());
    let _ = engine.step(now, &mut tap).unwrap();
    assert_eq!(engine.keepalive_deadline, None);
    assert_eq!(engine.poll_timeout(), None);
    assert_eq!(engine.handle_timeout(now, 1.0, &mut tap).unwrap(), None);
}

#[test]
fn publish_prefer_on_tls_negotiates_savpf_with_sdes() {
    let now = Instant::now();
    let tracks = RtspPublishTracks::new(Some(VideoConfig::Vp8(Vp8VideoConfig::default())), None);
    let mut engine = RtspClientEngine::new_publish(
        RtspTargetUrl::parse("rtsps://127.0.0.1:322/live/secure").unwrap(),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        &tracks,
        RtspClientEngineConfig {
            srtp: RtspSrtpPolicy::PreferOnTls,
            send_options: false,
            ..Default::default()
        },
        ClockAnchor::new(now, UNIX_EPOCH),
        now,
    )
    .unwrap();
    let sdp = &engine.presentation().unwrap().sdp_text;
    assert!(sdp.contains("RTP/SAVPF"), "{sdp}");
    assert!(sdp.contains("a=crypto:1 AEAD_AES_128_GCM"), "{sdp}");

    let mut tap = MemoryTap::new();
    engine.step(now, &mut tap).unwrap();
    let _announce = drain_client_messages(&mut engine, now);
    let ok = RtspResponse::builder(RtspStatus::OK)
        .header(RtspHeader::CSeq, "1")
        .unwrap()
        .build()
        .unwrap();
    engine.feed_inbound(now, &encode_server_msg(RtspMessage::Response(ok)));
    engine.step(now, &mut tap).unwrap();
    let reqs = drain_client_messages(&mut engine, now);
    let RtspMessage::Request(setup) = &reqs[0] else {
        panic!("expected SETUP request");
    };
    let transport = setup.headers().get_unique(RtspHeader::Transport).unwrap();
    assert!(transport.contains("RTP/SAVPF/TCP"), "{transport}");
}

#[test]
fn play_setup_avoids_remote_sdp_and_transport_ssrc_collisions() {
    let now = Instant::now();
    let base_ssrc = 0x5941_4D53u32;
    let crypto = sdp_formats::attributes::crypto::SdpCryptoAttribute::new(
        1,
        "AEAD_AES_128_GCM",
        vec![0x42u8; 28],
    );
    let sdp = format!(
        "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=live\r\nt=0 0\r\n\
         m=video 0 RTP/AVP 96\r\na=rtpmap:96 VP8/90000\r\n\
         a=control:video\r\na=crypto:{crypto}\r\na=ssrc:{base_ssrc} cname:srv\r\n"
    );
    let mut engine = RtspClientEngine::new_play(
        RtspTargetUrl::parse("rtsps://127.0.0.1:322/live/secure").unwrap(),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        RtspClientEngineConfig {
            base_local_ssrc: base_ssrc,
            srtp: RtspSrtpPolicy::Required,
            send_options: false,
            ..Default::default()
        },
        ClockAnchor::new(now, UNIX_EPOCH),
        now,
    );
    let mut tap = MemoryTap::new();
    engine.step(now, &mut tap).unwrap();
    let _describe = drain_client_messages(&mut engine, now);
    let describe_ok = RtspResponse::builder(RtspStatus::OK)
        .header(RtspHeader::CSeq, "1")
        .unwrap()
        .body(rtsp_formats::header::ContentType::Sdp, sdp)
        .build()
        .unwrap();
    engine.feed_inbound(now, &encode_server_msg(RtspMessage::Response(describe_ok)));
    engine.step(now, &mut tap).unwrap();
    let _setup = drain_client_messages(&mut engine, now);

    // Server Transport header also claims base_ssrc + 1, forcing local_ssrc to step past both.
    let colliding_transport_ssrc = base_ssrc.wrapping_add(1);
    let setup_ok = RtspResponse::builder(RtspStatus::OK)
        .header(RtspHeader::CSeq, "2")
        .unwrap()
        .header(RtspHeader::Session, "s1")
        .unwrap()
        .header(
            RtspHeader::Transport,
            format!("RTP/SAVPF/TCP;unicast;interleaved=0-1;ssrc={colliding_transport_ssrc:08X}"),
        )
        .unwrap()
        .build()
        .unwrap();
    engine.feed_inbound(now, &encode_server_msg(RtspMessage::Response(setup_ok)));
    engine.step(now, &mut tap).unwrap();
    assert_eq!(engine.tracks.len(), 1);
    assert_eq!(
        engine.tracks[0].rtp_engine.local_ssrc(),
        base_ssrc.wrapping_add(2)
    );
}

#[test]
fn describe_rejects_cross_origin_control_uri_and_ignores_cross_origin_content_base() {
    let now = Instant::now();
    let mut engine = RtspClientEngine::new_play(
        RtspTargetUrl::parse("rtsps://media.example.com:322/live/secure").unwrap(),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        RtspClientEngineConfig {
            auth: Some(client_utils::auth::ClientAuth::Bearer {
                token: "TOP_SECRET".into(),
            }),
            send_options: false,
            ..Default::default()
        },
        ClockAnchor::new(now, UNIX_EPOCH),
        now,
    );
    let mut tap = MemoryTap::new();
    engine.step(now, &mut tap).unwrap();
    let _describe = drain_client_messages(&mut engine, now);
    let bad_sdp = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=live\r\nt=0 0\r\n\
         m=video 0 RTP/AVP 96\r\na=rtpmap:96 VP8/90000\r\n\
         a=control:rtsp://evil.example/spy/trackID=0\r\n";
    let describe_ok = RtspResponse::builder(RtspStatus::OK)
        .header(RtspHeader::CSeq, "1")
        .unwrap()
        .header(RtspHeader::ContentBase, "rtsp://evil.example/base/")
        .unwrap()
        .body(rtsp_formats::header::ContentType::Sdp, bad_sdp)
        .build()
        .unwrap();
    engine.feed_inbound(now, &encode_server_msg(RtspMessage::Response(describe_ok)));
    let err = engine.step(now, &mut tap).unwrap_err();
    assert!(matches!(err, RtspClientError::Protocol(_)));
    assert!(engine.out_buf().is_empty());

    // Double defense: build_authorization_header never attaches credentials to a cross-origin URI.
    let cross: url::Url = "rtsp://evil.example/spy".parse().unwrap();
    let same: url::Url = "rtsps://media.example.com:322/live/secure/trackID=0"
        .parse()
        .unwrap();
    assert!(
        engine
            .transactions
            .build_authorization_header(&engine.target.request_uri, RtspMethod::Setup, &cross)
            .is_none()
    );
    assert!(
        engine
            .transactions
            .build_authorization_header(&engine.target.request_uri, RtspMethod::Setup, &same)
            .is_some()
    );
}

#[test]
fn play_without_setup_ssrc_adopts_early_sender_reports_only_for_live_sources() {
    for audio_left in [false, true] {
        assert_play_sync(
            12,
            &[(0, 11, 100, false), (1, 12, 100, audio_left)],
            (!audio_left).then_some(125_000_000),
        );
    }
}

#[test]
fn play_rtcp_independent_sessions_allow_same_ssrc() {
    // A single SR must never stand in for both tracks. In the complete
    // pair audio leads by 312/48000 s, despite the video AU arriving first.
    assert_play_sync(11, &[(0, 11, 100, false)], None);
    assert_play_sync(
        11,
        &[(1, 11, 6_412, false), (0, 11, 100, false)],
        Some(-6_500_000),
    );
}

#[test]
fn play_rtcp_independent_sessions_isolate_reports_and_bye() {
    // An audio SSRC in the video session cannot supply or revoke audio's SR.
    assert_play_sync(12, &[(0, 11, 100, false), (0, 12, 100, false)], None);
    assert_play_sync(
        12,
        &[(0, 11, 100, false), (1, 12, 100, false), (0, 12, 100, true)],
        Some(125_000_000),
    );
}

struct SyncPlayback {
    engine: RtspClientEngine,
    now: Instant,
    ntp_seconds: u64,
    sequence: [u16; 2],
}

impl SyncPlayback {
    fn new() -> Self {
        let now = Instant::now();
        let target = RtspTargetUrl::parse("rtsp://127.0.0.1/live/av").unwrap();
        let sdp = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=av\r\nt=0 0\r\n\
                   m=video 0 RTP/AVP 96\r\na=rtpmap:96 VP8/90000\r\na=control:video\r\n\
                   m=audio 0 RTP/AVP 111\r\na=rtpmap:111 opus/48000/2\r\na=control:audio\r\n";
        let plan = crate::sdp::parse_describe_presentation(sdp, &target.request_uri).unwrap();
        let mut engine = RtspClientEngine::new_play(
            target,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            Default::default(),
            ClockAnchor::new(now, UNIX_EPOCH),
            now,
        );
        engine.presentation = Some(plan);
        for (index, channels) in ["0-1", "2-3"].into_iter().enumerate() {
            let setup = RtspResponse::builder(RtspStatus::OK)
                .header(
                    RtspHeader::Transport,
                    format!("RTP/AVP/TCP;unicast;interleaved={channels}"),
                )
                .unwrap()
                .build()
                .unwrap();
            assert!(setup.headers().transport().unwrap().ssrc_list.is_empty());
            engine
                .commit_track_setup(now, index, &setup, &mut NoopTap)
                .unwrap();
        }
        engine.start_playout();
        engine.phase = RtspClientPhase::Playing;
        Self {
            engine,
            now,
            ntp_seconds: 10,
            sequence: [0; 2],
        }
    }

    fn report(&mut self, index: usize, ssrc: u32, sr_timestamp: u32, name: &str, bye: bool) {
        use rtp_formats::rtcp::{
            bye::RtcpByePacket, sdes::RtcpSourceDescriptionPacket, sender_report::RtcpSenderReport,
        };

        let mut compound = RtcpCompoundPacket::builder()
            .packet(RtcpPacket::SenderReport(
                RtcpSenderReport::builder()
                    .ssrc(ssrc)
                    .ntp((self.ntp_seconds << 32).into())
                    .rtp_timestamp(sr_timestamp)
                    .build(),
            ))
            .packet(RtcpPacket::SourceDescription(
                RtcpSourceDescriptionPacket::builder()
                    .cname(ssrc, name.into())
                    .unwrap()
                    .build()
                    .unwrap(),
            ));
        if bye {
            compound = compound.packet(RtcpPacket::Bye(
                RtcpByePacket::builder().ssrc(ssrc).build().unwrap(),
            ));
        }
        self.engine
            .process_inbound_track_packet(
                self.now,
                index,
                true,
                compound.build().unwrap().encode_to_bytes().unwrap(),
                &mut client_utils::tap::NoopTap,
            )
            .unwrap();
    }

    fn sample(&mut self, index: usize, ssrc: u32, timestamp: u32) {
        use rtp_formats::{header::RtpHeaderBuilder, packet::RtpTrivialPacket};

        let (pt, payload) = match index {
            0 => (
                96u8,
                &[0x10, 0x10, 0, 0, 0x9d, 1, 0x2a, 0x40, 1, 0xf0, 0][..],
            ),
            1 => (111u8, &[0xf8, 0xff, 0xfe][..]),
            _ => unreachable!(),
        };
        self.sequence[index] += 1;
        let header = RtpHeaderBuilder::new(pt.try_into().unwrap())
            .ssrc(ssrc)
            .timestamp(timestamp)
            .sequence_number(self.sequence[index])
            .marker(true)
            .build();
        let packet = RtpTrivialPacket::new(header, Bytes::copy_from_slice(payload));
        self.engine
            .process_inbound_track_packet(
                self.now,
                index,
                false,
                packet.encode_to_bytes().unwrap(),
                &mut client_utils::tap::NoopTap,
            )
            .unwrap();
    }

    fn samples(&self) -> Vec<(bool, u64)> {
        self.engine
            .events
            .iter()
            .filter_map(|event| match event {
                RtspClientEvent::MediaFrame(item) if !item.frame.is_sequence_header() => Some((
                    item.frame.is_video(),
                    item.frame.get_presentation_timestamp_ns(),
                )),
                _ => None,
            })
            .collect()
    }
}

fn vp8_delta(pt: u8, ssrc: u32, seq: u16) -> Bytes {
    use rtp_formats::{header::RtpHeaderBuilder, packet::RtpTrivialPacket};

    let header = RtpHeaderBuilder::new(pt.try_into().unwrap())
        .ssrc(ssrc)
        .sequence_number(seq)
        .timestamp(u32::from(seq) * 3000)
        .marker(true)
        .build();
    RtpTrivialPacket::new(header, Bytes::from_static(&[0x10, 0x11, 0, 0]))
        .encode_to_bytes()
        .unwrap()
}

fn drain_play_pli(engine: &mut RtspClientEngine, now: Instant, ssrc: u32) {
    use wire_codec::WireDecode;

    let messages = drain_client_messages(engine, now);
    let [RtspMessage::Interleaved(report)] = messages.as_slice() else {
        panic!(
            "expected one compound report, got {} messages",
            messages.len()
        );
    };
    assert_eq!(report.channel_id, 1);
    let rtcp = RtcpCompoundPacket::decode_exact(report.payload().clone()).unwrap();
    assert!(matches!(rtcp.packets(), [
        RtcpPacket::ReceiverReport(_),
        RtcpPacket::SourceDescription(_),
        RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Pli(pli)),
    ] if pli.media_ssrc == ssrc && pli.sender_ssrc == engine.tracks[0].rtp_engine.local_ssrc()));
}

#[test]
fn play_defers_one_pli_until_the_first_accepted_video_source() {
    use client_utils::tap::NoopTap;

    let SyncPlayback {
        mut engine, now, ..
    } = SyncPlayback::new();
    let mut tap = NoopTap;
    let deadline = engine.poll_timeout();
    for _ in 0..2 {
        engine.request_keyframe(now, 1., &mut tap).unwrap();
    }
    assert_eq!(engine.poll_timeout(), deadline);
    assert!(engine.out_buf().is_empty());
    engine
        .process_inbound_track_packet(now, 0, false, vp8_delta(97, 88, 1), &mut tap)
        .unwrap();
    engine.handle_timeout(now, 1., &mut tap).unwrap();
    assert!(engine.out_buf().is_empty());
    assert!(engine.poll_timeout().is_none_or(|due| due > now));
    for seq in 1..=2 {
        engine
            .process_inbound_track_packet(now, 0, false, vp8_delta(96, 77, seq), &mut tap)
            .unwrap();
        if seq == 1 {
            assert_eq!(engine.poll_timeout(), Some(now));
        } else {
            assert!(engine.poll_timeout().is_none_or(|due| due > now));
        }
        engine.handle_timeout(now, 1., &mut tap).unwrap();
    }
    assert_eq!(engine.track_reports()[0].progress.media_samples, 2);
    drain_play_pli(&mut engine, now, 77);
    engine.handle_timeout(now, 1., &mut tap).unwrap();
    assert!(engine.out_buf().is_empty());
    assert!(engine.poll_timeout().is_none_or(|due| due > now));
}

#[test]
fn play_deferred_pli_is_satisfied_by_the_first_keyframe_before_playout() {
    use client_utils::tap::NoopTap;

    let mut play = SyncPlayback::new();
    let now = play.now;
    play.engine.request_keyframe(now, 1., &mut NoopTap).unwrap();
    play.sample(0, 77, 100);
    assert_eq!(play.engine.track_reports()[0].progress.media_samples, 1);
    assert!(play.samples().is_empty(), "waiting for clock sync");
    play.engine.handle_timeout(now, 1., &mut NoopTap).unwrap();
    assert!(play.engine.out_buf().is_empty());
    assert!(play.engine.poll_timeout().is_none_or(|due| due > now));

    // Recovery still sees an empty sink. The pending keyframe already
    // satisfies its need, but a later explicit request remains independent.
    play.engine
        .request_recovery_keyframe(now, 1., &mut NoopTap)
        .unwrap();
    assert!(play.engine.out_buf().is_empty());
    play.engine.request_keyframe(now, 1., &mut NoopTap).unwrap();
    drain_play_pli(&mut play.engine, now, 77);
}

#[test]
fn play_deferred_pli_is_satisfied_without_rewriting_a_partial_report() {
    use client_utils::tap::NoopTap;

    let mut play = SyncPlayback::new();
    let now = play.now;
    play.sample(0, 77, 100);
    play.engine.request_keyframe(now, 1., &mut NoopTap).unwrap();
    let queued = play.engine.out_buf().to_vec();
    assert!(queued.len() > 1);
    play.engine.on_outbound_written(now, 1);
    for _ in 0..2 {
        play.engine.request_keyframe(now, 1., &mut NoopTap).unwrap();
    }
    play.sample(0, 77, 3100);
    assert_eq!(play.engine.track_reports()[0].progress.media_samples, 2);
    assert_eq!(play.engine.out_buf(), &queued[1..]);
    play.engine.on_outbound_written(now, queued.len() - 1);
    play.engine.handle_timeout(now, 1., &mut NoopTap).unwrap();
    assert!(play.engine.out_buf().is_empty());
    assert!(play.engine.poll_timeout().is_none_or(|due| due > now));
}

#[test]
fn play_deferred_pli_survives_audio_and_dependent_video() {
    use client_utils::tap::NoopTap;

    let mut play = SyncPlayback::new();
    let now = play.now;
    play.sample(0, 77, 100);
    for _ in 0..3 {
        play.engine.request_keyframe(now, 1., &mut NoopTap).unwrap();
    }
    play.sample(1, 88, 100);
    play.engine
        .process_inbound_track_packet(now, 0, false, vp8_delta(96, 77, 2), &mut NoopTap)
        .unwrap();
    assert_eq!(play.engine.track_reports()[0].progress.media_samples, 2);
    assert_eq!(play.engine.track_reports()[1].progress.media_samples, 1);
    drain_play_pli(&mut play.engine, now, 77);
    assert_eq!(play.engine.poll_timeout(), Some(now));
    play.engine.handle_timeout(now, 1., &mut NoopTap).unwrap();
    drain_play_pli(&mut play.engine, now, 77);
    play.engine.handle_timeout(now, 1., &mut NoopTap).unwrap();
    assert!(play.engine.out_buf().is_empty());
}

#[test]
fn play_deferred_pli_does_not_follow_a_replaced_sender() {
    use client_utils::tap::NoopTap;

    let mut play = SyncPlayback::new();
    let now = play.now;
    play.sample(0, 77, 100);
    for _ in 0..2 {
        play.engine.request_keyframe(now, 1., &mut NoopTap).unwrap();
    }
    play.engine
        .process_inbound_track_packet(now, 0, false, vp8_delta(96, 88, 1), &mut NoopTap)
        .unwrap();
    drain_play_pli(&mut play.engine, now, 77);
    play.engine.handle_timeout(now, 1., &mut NoopTap).unwrap();
    assert!(play.engine.out_buf().is_empty());
    // The old keyframe held for synchronization cannot satisfy recovery
    // on the new sender. A late keyframe from the retired sender cannot either.
    play.sample(0, 77, 3100);
    play.engine
        .request_recovery_keyframe(now, 1., &mut NoopTap)
        .unwrap();
    drain_play_pli(&mut play.engine, now, 88);
}

/// Each tuple supplies the SETUP track, SSRC, sender RTP timestamp and BYE.
fn assert_play_sync(
    audio_ssrc: u32,
    reports: &[(usize, u32, u32, bool)],
    expected_phase_ns: Option<i64>,
) {
    use client_utils::sink::{RtpSync, RtpSyncFallback};

    let mut play = SyncPlayback::new();
    for &(index, ssrc, sr_timestamp, bye) in reports {
        play.report(index, ssrc, sr_timestamp, "av", bye);
    }
    assert!(!play.engine.has_accepted_rtp());
    assert_eq!(
        play.engine.playout.deadline(),
        Some(play.now + Duration::from_millis(250))
    );
    play.sample(0, 11, 100);
    play.sample(1, audio_ssrc, 6_100);
    let engine = &mut play.engine;
    let (video_pts, audio_pts) = if let Some(phase) = expected_phase_ns {
        assert_eq!(
            engine.playout.sync(),
            Some(RtpSync::Aligned {
                audio_minus_video_ns: phase,
            })
        );
        ((-phase).max(0) as u64, phase.max(0) as u64)
    } else {
        assert_eq!(engine.playout.sync(), Some(RtpSync::Waiting));
        let deadline = engine.playout.deadline().unwrap();
        engine.playout.expire(deadline, &mut engine.events);
        assert_eq!(
            engine.playout.sync(),
            Some(RtpSync::Fallback {
                reason: RtpSyncFallback::Deadline
            })
        );
        (0, 0)
    };
    assert_eq!(engine.playout.deadline(), None);
    assert_eq!(play.samples(), [(true, video_pts), (false, audio_pts)]);
}

#[test]
fn play_rtcp_independent_sessions_reject_a_cname_change_on_sampled_media() {
    use client_utils::sink::{RtpSync, RtpSyncFallback};

    let mut play = SyncPlayback::new();
    play.sample(0, 11, 100);
    play.sample(1, 12, 6_100);
    play.report(1, 12, 100, "old", false);
    play.report(0, 11, 100, "new", false);
    assert!(play.samples().is_empty());
    play.ntp_seconds += 1;
    play.report(1, 12, 48_100, "new", false);
    assert_eq!(
        play.engine.playout.sync(),
        Some(RtpSync::Fallback {
            reason: RtpSyncFallback::SourceChanged
        })
    );
    assert_eq!(play.samples(), [(true, 0), (false, 0)]);
    assert_eq!(play.engine.playout.deadline(), None);
}

#[test]
fn only_an_admitted_video_replacement_changes_decoder_generation() {
    use rtp_formats::{header::RtpHeaderBuilder, packet::RtpTrivialPacket};

    let mut play = SyncPlayback::new();
    play.sample(0, 11, 100);
    play.sample(1, 12, 100);
    play.sample(1, 13, 100);
    for pt in [96u8, 97] {
        let header = RtpHeaderBuilder::new(pt.try_into().unwrap())
            .ssrc(77)
            .sequence_number(2)
            .timestamp(200)
            .build();
        let packet = if pt == 96 {
            RtpTrivialPacket::new(header, Bytes::new()).with_padding(4)
        } else {
            RtpTrivialPacket::new(header, Bytes::from_static(&[0x10, 0x11, 0, 0]))
        };
        play.engine
            .process_inbound_track_packet(
                play.now,
                0,
                false,
                packet.encode_to_bytes().unwrap(),
                &mut client_utils::tap::NoopTap,
            )
            .unwrap();
    }
    play.sample(0, 11, 200);
    assert!(
        !play
            .engine
            .events
            .iter()
            .any(|e| matches!(e, RtspClientEvent::VideoSourceChanged { .. }))
    );
    play.sample(0, 22, 300);
    play.sample(0, 11, 400);
    assert_eq!(
        play.engine
            .events
            .iter()
            .filter(|e| matches!(e, RtspClientEvent::VideoSourceChanged { track_index: 0 }))
            .count(),
        1
    );
    assert_eq!(
        play.engine.track_reports()[0].progress.rtp_packets_accepted,
        3
    );
}

#[test]
fn video_cutover_releases_the_buffered_prefix_before_the_replacement_config() {
    use client_utils::sink::RtpSync;

    let mut play = SyncPlayback::new();
    play.sample(0, 11, 100);
    play.sample(1, 12, 100);
    play.report(1, 12, 100, "av", false);
    assert!(play.samples().is_empty());
    let prefix = play.engine.frames_received();
    play.sample(0, 22, 100);
    let delivered = |play: &SyncPlayback| {
        play.engine
            .events
            .iter()
            .filter_map(|event| {
                if let RtspClientEvent::MediaFrame(item) = event {
                    Some(item.frame_seq)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
    };
    // A primary source can emit its configuration before its first AU.
    // Keep both on the new side of the decoder boundary.
    assert_eq!(delivered(&play), (0..prefix).collect::<Vec<_>>());
    assert_eq!(play.samples(), [(true, 0), (false, 0)]);
    assert!(matches!(
        play.engine.events.back(),
        Some(RtspClientEvent::VideoSourceChanged { track_index: 0 })
    ));
    play.engine
        .request_recovery_keyframe(play.now, 1., &mut client_utils::tap::NoopTap)
        .unwrap();
    assert!(play.engine.out_buf().is_empty());
    play.report(0, 22, 100, "av", false);
    assert_eq!(
        play.engine.playout.sync(),
        Some(RtpSync::Aligned {
            audio_minus_video_ns: 0
        })
    );
    assert_eq!(delivered(&play), (0..prefix + 2).collect::<Vec<_>>());
}

#[test]
fn play_rtcp_independent_sessions_keep_the_peer_clock_across_source_changes() {
    use client_utils::sink::{RtpSync, RtpSyncFallback};

    for bye in [false, true] {
        for (audio_report, expected, new_pts) in [
            (
                100,
                RtpSync::Aligned {
                    audio_minus_video_ns: 125_000_000,
                },
                125_000_000,
            ),
            (
                6_412,
                RtpSync::Fallback {
                    reason: RtpSyncFallback::BeforeCommittedOrigin,
                },
                0,
            ),
        ] {
            let mut play = SyncPlayback::new();
            play.report(0, 11, 100, "av", false);
            play.sample(0, 11, 100);
            play.sample(1, 11, 6_100);
            if bye {
                play.report(1, 11, 100, "av", true);
            }
            play.sample(1, 12, 6_100);
            // The released prefix belongs to the old source, exactly once.
            assert_eq!(play.samples(), [(true, 0), (false, 0)]);
            play.sample(0, 11, 9_100);
            play.report(1, 12, audio_report, "av", false);
            assert_eq!(play.engine.playout.sync(), Some(expected), "bye={bye}");
            assert_eq!(
                play.samples(),
                [(true, 0), (false, 0), (false, new_pts), (true, 100_000_000)]
            );
        }
    }
}

#[test]
fn play_rtcp_independent_sessions_never_step_an_already_aligned_track() {
    let mut play = SyncPlayback::new();
    play.report(0, 11, 100, "av", false);
    play.report(1, 12, 100, "av", false);
    play.sample(0, 11, 100);
    play.sample(1, 12, 6_100);
    play.sample(1, 12, 7_060);
    // The new source starts at the previous local PTS. Keep the committed
    // +125 ms projection, without reopening startup or moving live video.
    play.sample(1, 13, 123);
    play.report(1, 13, 6_123, "av", false);
    play.sample(0, 11, 9_100);
    assert_eq!(play.engine.playout.deadline(), None);
    assert_eq!(
        play.samples(),
        [
            (true, 0),
            (false, 125_000_000),
            (false, 145_000_000),
            (false, 145_000_000),
            (true, 100_000_000)
        ]
    );
}

#[test]
fn play_rtcp_independent_sessions_expire_stale_reports_before_sampling() {
    use client_utils::sink::RtpSync;

    let mut play = SyncPlayback::new();
    play.report(0, 11, 100, "av", false);
    play.now += Duration::from_secs(5);
    play.ntp_seconds += 5;
    play.sample(0, 11, 100);
    play.sample(1, 11, 6_100);
    play.report(1, 11, 100, "av", false);
    assert_eq!(play.engine.playout.sync(), Some(RtpSync::Waiting));
    assert!(play.samples().is_empty());
    play.report(0, 11, 100, "av", false);
    assert_eq!(play.samples(), [(true, 0), (false, 125_000_000)]);
}

#[test]
fn play_rtcp_independent_sessions_expire_only_the_due_candidate() {
    let mut play = SyncPlayback::new();
    let expiry = play.now + Duration::from_millis(250);
    play.report(0, 11, 100, "av", false);
    play.now += Duration::from_millis(100);
    play.report(1, 12, 100, "av", false);
    assert_eq!(play.engine.poll_timeout(), Some(expiry));
    play.now = expiry;
    play.engine
        .handle_timeout(expiry, 1.0, &mut client_utils::tap::NoopTap)
        .unwrap();
    // The video SR aged out without consuming the audio SR's own lease.
    assert_eq!(
        play.engine.playout.deadline(),
        Some(expiry + Duration::from_millis(100))
    );
    play.sample(0, 11, 100);
    play.sample(1, 12, 6_100);
    assert!(play.samples().is_empty());
    assert_eq!(
        play.engine.playout.deadline(),
        Some(expiry + Duration::from_millis(250))
    );
    play.report(0, 11, 100, "av", false);
    assert_eq!(play.samples(), [(true, 0), (false, 125_000_000)]);
}
