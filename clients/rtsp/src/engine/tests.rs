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
        engine.commit_track_setup(now, 0, &setup).unwrap();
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
        let [(_, TapEvent::TransportUnit { id, .. }), lineage @ ..] = events.as_slice() else {
            panic!("expected the source RTP packet");
        };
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

fn aac_play_engine(now: Instant) -> RtspClientEngine {
    let sdp = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=audio\r\nt=0 0\r\n\
           m=audio 0 RTP/AVP 98\r\na=rtpmap:98 MPEG4-GENERIC/48000/2\r\n\
           a=fmtp:98 streamtype=5;profile-level-id=1;mode=AAC-hbr;config=1194;\
           sizeLength=13;indexLength=3;indexDeltaLength=3;constantDuration=960;\
           maxDisplacement=76800;de-interleaveBufferSize=80\r\na=control:track1\r\n";
    play_engine_with_sdp(now, sdp)
}

fn play_engine_with_sdp(now: Instant, sdp: &str) -> RtspClientEngine {
    let target = RtspTargetUrl::parse("rtsp://127.0.0.1/live/sample").unwrap();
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
    engine.presentation = Some(plan);
    let setup = RtspResponse::builder(RtspStatus::OK)
        .header(RtspHeader::Transport, "RTP/AVP/TCP;unicast;interleaved=0-1")
        .unwrap()
        .build()
        .unwrap();
    engine.commit_track_setup(now, 0, &setup).unwrap();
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

#[test]
fn aac_batches_resume_after_delivery_and_finish_once() {
    use client_utils::tap::NoopTap;
    use rtp_formats::{header::RtpHeaderBuilder, packet::RtpTrivialPacket};
    let now = Instant::now();
    for eof in [false, true] {
        let mut engine = aac_play_engine(now);
        let mut tap = NoopTap;
        let mut send = |seq: u16| {
            let header = RtpHeaderBuilder::new(98.try_into().unwrap())
                .ssrc(123)
                .sequence_number(seq)
                .timestamp(u32::from(seq) * 200 * 960)
                .marker(true)
                .build();
            let mut payload = 3200u16.to_be_bytes().to_vec();
            payload.extend_from_slice(&[0, 8].repeat(200));
            payload.extend_from_slice(&[seq as u8; 200]);
            let raw = RtpTrivialPacket::new(header, payload.into())
                .encode_to_bytes()
                .unwrap();
            engine
                .process_inbound_track_packet(now, 0, false, raw, &mut tap)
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
        let raw = RtpTrivialPacket::new(header, payload.into())
            .encode_to_bytes()
            .unwrap();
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
    assert_eq!(sources.len(), 38);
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
    assert_eq!(units.as_slice(), &[sources[34], sources[37]]);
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
    let pkts = server_egress.take_transport_batch().unwrap();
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
    assert!(events.iter().any(|(_, e)| matches!(
        e,
        TapEvent::Qos(TapQosEvent::SequenceGap { track_key: 0, .. })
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

#[test]
fn publish_batches_wait_for_writes_and_keep_one_lineage_and_clock_per_frame() {
    use rtp_formats::packet::RtpTrivialPacket;
    use wire_codec::WireDecode;

    let now = Instant::now();
    for udp in [false, true] {
        let tracks =
            RtspPublishTracks::new(Some(VideoConfig::Vp8(Vp8VideoConfig::default())), None);
        let mut engine = RtspClientEngine::new_publish(
            RtspTargetUrl::parse("rtsp://127.0.0.1/live/batches").unwrap(),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            &tracks,
            RtspClientEngineConfig {
                rtp_mtu: 300,
                ..Default::default()
            },
            ClockAnchor::new(now, UNIX_EPOCH),
            now,
        )
        .unwrap();
        let transport = if udp {
            "RTP/AVP;unicast;server_port=51000-51001;mode=RECORD"
        } else {
            "RTP/AVP/TCP;unicast;interleaved=0-1;mode=RECORD"
        };
        let setup = RtspResponse::builder(RtspStatus::OK)
            .header(RtspHeader::Transport, transport)
            .unwrap()
            .build()
            .unwrap();
        engine.commit_track_setup(now, 0, &setup).unwrap();
        engine.phase = RtspClientPhase::Recording;
        let mut tap = MemoryTap::new();
        assert!(matches!(
            engine.step(now, &mut tap).unwrap(),
            Some(RtspClientEvent::TrackSetupCompleted { .. })
        ));
        let frame = |ms, size| {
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
        };
        engine
            .push_media_frame(now, frame(40, 20_000), &mut tap)
            .unwrap();
        assert!(engine.has_pending_sample());
        assert!(matches!(
            engine.push_media_frame(now, frame(80, 30), &mut tap),
            Err(RtspClientError::RtpAdapter(
                rtp_adapter::errors::RtpAdapterError::PendingSample
            ))
        ));
        let mut packets = Vec::new();
        let mut batches = 0;
        loop {
            let before = packets.len();
            let sent = engine.rtp_packets_sent();
            assert!(!engine.can_resume_egress());
            if udp {
                let first = engine.pop_outbound_udp().unwrap();
                packets.push(RtpTrivialPacket::decode_exact(first.payload).unwrap());
                engine.resume_egress(now, &mut tap).unwrap();
                assert_eq!(engine.rtp_packets_sent(), sent);
                while let Some(datagram) = engine.pop_outbound_udp() {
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
                let pli = RtcpCompoundPacket::builder()
                    .packet(RtcpPacket::ReceiverReport(
                        rtp_formats::rtcp::receiver_report::RtcpReceiverReport::builder()
                            .ssrc(0x12345678)
                            .build(),
                    ))
                    .packet(RtcpPacket::SourceDescription(
                        rtp_formats::rtcp::sdes::RtcpSourceDescriptionPacket::builder()
                            .cname(0x12345678, "rtsp-server".to_string())
                            .unwrap()
                            .build()
                            .unwrap(),
                    ))
                    .packet(RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Pli(
                        RtcpPliPacket::new(0x12345678, engine.config.base_local_ssrc),
                    )))
                    .build()
                    .unwrap();
                engine
                    .process_inbound_track_packet(
                        now,
                        0,
                        true,
                        pli.encode_to_bytes().unwrap(),
                        &mut tap,
                    )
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
            .push_media_frame(now, frame(80, 30), &mut tap)
            .unwrap();
        let next = if udp {
            engine.pop_outbound_udp().unwrap().payload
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
