use std::time::{Duration, SystemTime};

use rtp_formats::{
    header::RtpHeaderBuilder,
    rtcp::{
        feedback::{NackEntry, RtcpFeedbackPacket},
        receiver_report::RtcpReceiverReport,
        report_block::ReportBlock,
        sdes::RtcpSourceDescriptionPacket,
        simple_ntp::SimpleShortNtp,
    },
};
use tokio_util::bytes::Bytes;
use wire_codec::WireEncode;

use super::*;

#[test]
fn test_rfc5761_demux() {
    assert!(!is_rtcp_packet(&[0x80, 96]));
    assert!(!is_rtcp_packet(&[0x80, 0x80 | 111]));
    assert!(is_rtcp_packet(&[0x80, 200]));
    assert!(is_rtcp_packet(&[0x80, 201]));
    assert!(is_rtcp_packet(&[0x81, 205]));
    assert!(is_rtcp_packet(&[0x81, 206]));
}

#[test]
fn test_muxed_engine_nack_retransmit_pli_and_rtt() {
    let t0 = Instant::now();
    let anchor = ClockAnchor::new(t0, SystemTime::now());
    let mut engine = RtpMuxedEngine::with_clock_anchor(anchor);
    let video_ssrc = 0x1122_3344;
    let rtx_ssrc = 0x9988_7766;
    let peer_ssrc = 0x5566_7788;
    engine.add_track(video_ssrc, 90_000, 1_000_000, Some("yams".into()), 64);
    engine.set_track_codec(video_ssrc, 96, iana_formats::media_types::SUBTYPE_H264);
    engine.configure_outbound_rtx(
        video_ssrc,
        rtx_ssrc,
        97u8.try_into().unwrap(),
        90_000,
        Some("yams".into()),
    );

    let mut dedicated = RtpTrackEngine::new(
        video_ssrc,
        90_000,
        1_000_000,
        Some("yams".into()),
        64,
        anchor,
    );
    dedicated.configure_outbound_rtx(rtx_ssrc, 97u8.try_into().unwrap());
    let sr_send_time = t0 + Duration::from_millis(100);
    for seq in 10..=14u16 {
        let hdr = RtpHeaderBuilder::new(96u8.try_into().unwrap())
            .sequence_number(seq)
            .timestamp(u32::from(seq) * 3000)
            .ssrc(video_ssrc)
            .build();
        let pkt = RtpTrivialPacket::new(hdr, Bytes::from_static(&[0xAA, 0xBB, 0xCC, 0xDD]));
        engine.on_outgoing_rtp(&pkt, sr_send_time);
        dedicated.on_outbound_rtp(sr_send_time, &pkt);
    }

    let _sr = engine
        .build_rtcp_report(video_ssrc, sr_send_time, Vec::new())
        .unwrap()
        .expect("SR generated");

    let lsr = SimpleShortNtp::from(anchor.wall_at(sr_send_time));
    let dlsr = 16_384; // 250ms in 1/65536s units
    let rr_recv_time = sr_send_time + Duration::from_millis(280);

    let rb = ReportBlock::builder()
        .ssrc(video_ssrc)
        .fraction_lost(0.0)
        .cumulative_packet_lost(0)
        .highest_sequence_number_received(14)
        .last_sr(lsr)
        .delay_since_last_sr(dlsr)
        .build();
    let rr_pkt = RtcpReceiverReport::builder()
        .ssrc(peer_ssrc)
        .report_block(rb)
        .unwrap()
        .build();
    let rr = RtcpPacket::ReceiverReport(rr_pkt);
    let sdes = RtcpPacket::SourceDescription(
        RtcpSourceDescriptionPacket::builder()
            .cname(peer_ssrc, "peer".to_string())
            .unwrap()
            .build()
            .unwrap(),
    );
    let nack = RtcpPacket::TransportFeedback(RtcpFeedbackPacket::Nack(RtcpNackPacket::new(
        peer_ssrc,
        video_ssrc,
        NackEntry::from_sequence_numbers(&[10, 12]),
    )));
    let pli = RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Pli(RtcpPliPacket::new(
        peer_ssrc, video_ssrc,
    )));

    let compound = RtcpCompoundPacket::builder()
        .packet(rr)
        .packet(sdes)
        .packet(nack)
        .packet(pli)
        .build()
        .unwrap();
    let bytes = compound.encode_to_bytes().unwrap();

    let (_, events) = dedicated
        .on_inbound_rtcp_bytes(rr_recv_time, &bytes)
        .unwrap();
    let RtpFeedbackEvent::Nack {
        retransmit_packets: prepared,
        ..
    } = &events[0]
    else {
        panic!("dedicated track did not process NACK");
    };
    let out = engine.on_incoming_packet(&bytes, rr_recv_time).unwrap();
    let before_send = engine
        .inspect_outbound_track(video_ssrc, rr_recv_time)
        .unwrap();
    assert_eq!(
        (before_send.retransmitted_pkts, before_send.rtx_packets_tx),
        (0, 0)
    );
    match out {
        MuxedPacketOutput::Rtcp {
            feedback_events, ..
        } => {
            assert_eq!(feedback_events.len(), 2);
            match &feedback_events[0] {
                RtpFeedbackEvent::Nack {
                    lost_seqs,
                    retransmit_packets,
                    is_rtx,
                    ..
                } => {
                    assert!(is_rtx);
                    assert_eq!(lost_seqs, &[10, 12]);
                    assert_eq!(retransmit_packets.len(), 2);
                    assert_eq!(prepared.len(), retransmit_packets.len());
                    for (single, muxed) in prepared.iter().zip(retransmit_packets) {
                        assert_eq!(
                            single.encode_to_bytes().unwrap(),
                            muxed.encode_to_bytes().unwrap()
                        );
                    }
                    assert_eq!(retransmit_packets[0].header.ssrc, rtx_ssrc);
                    assert_eq!(retransmit_packets[0].header.payload_type(), 97);
                    assert_eq!(retransmit_packets[0].header.sequence_number, 1);
                    assert_eq!(&retransmit_packets[0].payload[..2], &[0, 10]);
                    assert_eq!(retransmit_packets[1].header.sequence_number, 2);
                    assert_eq!(&retransmit_packets[1].payload[..2], &[0, 12]);
                    engine.record_retransmitted(video_ssrc, retransmit_packets.len() as u64);
                    for rtx_pkt in retransmit_packets {
                        engine.on_outgoing_rtx(video_ssrc, rtx_pkt, rr_recv_time);
                    }
                }
                other => panic!("expected Nack event, got {:?}", other),
            }
            assert!(matches!(
                feedback_events[1],
                RtpFeedbackEvent::Pli {
                    sender_ssrc: 0x5566_7788,
                    media_ssrc: 0x1122_3344,
                }
            ));
        }
        other => panic!("expected Rtcp output, got {:?}", other),
    }

    let snap = engine
        .inspect_outbound_track(video_ssrc, rr_recv_time)
        .unwrap();
    assert_eq!(
        dedicated.inspect_outbound(rr_recv_time).retransmitted_pkts,
        0
    );
    for packet in prepared {
        dedicated.confirm_retransmission(rr_recv_time, packet);
    }
    let other = dedicated.inspect_outbound(rr_recv_time);
    assert_eq!(snap.retransmitted_pkts, other.retransmitted_pkts);
    assert_eq!(snap.rtx_packets_tx, other.rtx_packets_tx);
    assert_eq!(snap.rtx_bytes_tx, other.rtx_bytes_tx);
    assert_eq!(snap.pli_rx_count, other.pli_rx_count);
    assert_eq!(snap.packets_tx, 5);
    assert_eq!(snap.sr_tx_count, 1);
    assert_eq!(snap.rr_rx_count, 1);
    assert_eq!(snap.nack_rx_count, 1);
    assert_eq!(snap.retransmitted_pkts, 2);
    assert_eq!(snap.rtx_ssrc, Some(rtx_ssrc));
    assert_eq!(snap.rtx_payload_type, Some(97));
    assert_eq!(snap.rtx_packets_tx, 2);
    assert!(snap.rtx_bytes_tx > 0);
    assert_eq!(snap.pli_rx_count, 1);
    let rtt = snap.rtt_ms.expect("RFC 3550 RTT computed from LSR/DLSR");
    assert!(
        (rtt - 30.0).abs() < 1.0,
        "expected ~30ms RTT, got {rtt:.3}ms"
    );
}

#[test]
fn dedicated_and_muxed_receivers_share_nack_cooldown_and_abandonment() {
    let start = Instant::now();
    let clock = ClockAnchor::new(start, SystemTime::UNIX_EPOCH);
    let (sender, media) = (1, 2);
    let mut single = RtpTrackEngine::new(sender, 90_000, 512_000, None, 32, clock);
    let mut mux = RtpMuxedEngine::with_clock_anchor(clock);
    for ssrc in [sender, media] {
        mux.add_track(ssrc, 90_000, 512_000, None, 32);
    }
    for seq in [65534, 0] {
        let header = RtpHeaderBuilder::new(96u8.try_into().unwrap())
            .ssrc(media)
            .sequence_number(seq)
            .build();
        let bytes = RtpTrivialPacket::new(header, Bytes::from_static(b"data"))
            .encode_to_bytes()
            .unwrap();
        single.on_inbound_muxed_bytes(start, &bytes).unwrap();
        mux.on_incoming_packet(&bytes, start).unwrap();
    }
    for ms in [0, 59, 60, 200] {
        let now = start + Duration::from_millis(ms);
        let a = single.poll_nack_at(media, now);
        let b = mux.poll_nack_at(sender, media, now);
        if b.0.is_some() {
            assert_eq!(
                mux.inspect_inbound_track(sender, None, start)
                    .unwrap()
                    .nack_tx_count,
                usize::from(ms == 60) as u64
            );
            mux.record_nack_sent(sender);
        }
        for (packet, abandoned) in [a, b] {
            assert_eq!(packet.is_some(), matches!(ms, 0 | 60));
            if let Some(nack) = packet {
                assert_eq!((nack.sender_ssrc, nack.media_ssrc), (sender, media));
                assert_eq!(nack.lost_sequence_numbers(), [u16::MAX]);
            }
            if ms == 200 {
                assert_eq!(abandoned, [u16::MAX]);
            } else {
                assert!(abandoned.is_empty());
            }
        }
    }
    assert_eq!(single.inspect_inbound(None, start).nack_tx_count, 2);
    assert_eq!(
        mux.inspect_inbound_track(sender, None, start)
            .unwrap()
            .nack_tx_count,
        2
    );
    assert_eq!(
        mux.inspect_inbound_track(media, None, start)
            .unwrap()
            .nack_tx_count,
        0
    );
}

#[test]
fn rtcp_rsize_accepts_standalone_rr_and_feedback_while_compound_rejects_them() {
    use crate::errors::RtpSessionError;
    use rtp_formats::errors::RtpError;

    let t0 = Instant::now();
    let anchor = ClockAnchor::new(
        t0,
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_750_000_000),
    );
    let video_ssrc = 0x1122_3344;
    let peer_ssrc = 0x5566_7788;
    let mut engine = RtpMuxedEngine::with_clock_anchor(anchor);
    engine.add_track(video_ssrc, 90_000, 2_000_000, Some("srv".into()), 64);
    let rtp_hdr = RtpHeaderBuilder::new(96u8.try_into().unwrap())
        .ssrc(video_ssrc)
        .sequence_number(10)
        .timestamp(90_000)
        .build();
    let rtp_pkt = RtpTrivialPacket::new(rtp_hdr, Bytes::from_static(&[1, 2, 3, 4]));
    engine.on_outgoing_rtp(&rtp_pkt, t0);
    let _sr = engine
        .build_rtcp_report(video_ssrc, t0 + Duration::from_millis(50), Vec::new())
        .unwrap()
        .unwrap();
    let lsr = SimpleShortNtp::from(anchor.wall_at(t0 + Duration::from_millis(50)));

    let dlsr = (0.015_f64 * 65536.0) as u32;
    let rb = ReportBlock::builder()
        .ssrc(video_ssrc)
        .highest_sequence_number_received(10)
        .last_sr(lsr)
        .delay_since_last_sr(dlsr)
        .build();
    let rr = RtcpPacket::ReceiverReport(
        RtcpReceiverReport::builder()
            .ssrc(peer_ssrc)
            .report_block(rb)
            .unwrap()
            .build(),
    );
    let pli = RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Pli(RtcpPliPacket::new(
        peer_ssrc, video_ssrc,
    )));
    let standalone_rr = RtcpCompoundPacket::builder()
        .packet(rr)
        .build_reduced()
        .unwrap()
        .encode_to_bytes()
        .unwrap();
    let pli_then_rr = RtcpCompoundPacket::builder()
        .packet(pli)
        .packet(RtcpPacket::ReceiverReport(
            RtcpReceiverReport::builder().ssrc(peer_ssrc).build(),
        ))
        .build_reduced()
        .unwrap()
        .encode_to_bytes()
        .unwrap();

    // Default (strict RFC 3550 compound) rejects both Chromium reduced-size forms.
    assert!(matches!(
        engine.on_incoming_packet(&standalone_rr, t0 + Duration::from_millis(80)),
        Err(RtpSessionError::RtpFormatError(
            RtpError::MissingCnameInRtcpCompound
        ))
    ));
    assert!(matches!(
        engine.on_incoming_packet(&pli_then_rr, t0 + Duration::from_millis(80)),
        Err(RtpSessionError::RtpFormatError(
            RtpError::BadFirstPacketInRtcpCompound
        ))
    ));

    // After negotiating a=rtcp-rsize, both are accepted and advance stats & feedback.
    engine.set_rtcp_rsize(true);
    let rr_time = t0 + Duration::from_millis(80);
    assert!(matches!(
        engine.on_incoming_packet(&standalone_rr, rr_time).unwrap(),
        MuxedPacketOutput::Rtcp { .. }
    ));
    let out = engine.on_incoming_packet(&pli_then_rr, rr_time).unwrap();
    match out {
        MuxedPacketOutput::Rtcp {
            feedback_events, ..
        } => {
            assert!(matches!(
                feedback_events.as_slice(),
                [RtpFeedbackEvent::Pli { media_ssrc, .. }] if *media_ssrc == video_ssrc
            ));
        }
        other => panic!("expected Rtcp output, got {other:?}"),
    }
    let snap = engine.inspect_outbound_track(video_ssrc, rr_time).unwrap();
    assert_eq!(snap.rr_rx_count, 2);
    assert_eq!(snap.pli_rx_count, 1);
    let rtt = snap.rtt_ms.expect("RTT computed from reduced-size RR");
    assert!((rtt - 15.0).abs() < 1.0, "unexpected RTT: {rtt}");
}

#[test]
fn minimal_compound_feedback_preserves_periodic_report_interval_and_explicit_rtcp_rejects_empty() {
    use rtp_formats::rtcp::sdes::RtcpSourceDescriptionPacket;
    use wire_codec::WireDecode;

    let t0 = Instant::now();
    let local_ssrc = 0x1000_0001;
    let remote_ssrc = 0x2000_0002;
    let mut engine = RtpMuxedEngine::new();
    engine.add_track(local_ssrc, 90_000, 2_000_000, Some("srv".into()), 64);

    // Complete probation at seq 1, drop seq 2, receive seq 3 (expected=3, lost=1 => fraction_lost ~ 1/3).
    for seq in [0u16, 1u16, 3u16] {
        let hdr = RtpHeaderBuilder::new(96u8.try_into().unwrap())
            .ssrc(remote_ssrc)
            .sequence_number(seq)
            .timestamp(u32::from(seq) * 3000)
            .build();
        let pkt = RtpTrivialPacket::new(hdr, Bytes::from_static(&[1, 2, 3, 4]));
        engine.record_remote_rtp_for_receiver(local_ssrc, &pkt, t0);
    }

    let deadline_before = engine.poll_track_rtcp_timeout(local_ssrc);
    let pli = RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Pli(RtpMuxedEngine::build_pli(
        local_ssrc,
        remote_ssrc,
    )));
    // Unregistered sender returns Ok(None) when rtcp-rsize is disabled.
    assert!(
        engine
            .build_feedback_packet(0xDEAD_BEEF, pli.clone())
            .unwrap()
            .is_none()
    );
    let minimal = engine
        .build_feedback_packet(local_ssrc, pli.clone())
        .unwrap()
        .unwrap();
    let wire = minimal.encode_to_bytes().unwrap();
    let reparsed = RtcpCompoundPacket::decode_exact(wire).unwrap();
    assert_eq!(reparsed.packets().len(), 3);
    assert!(matches!(
        &reparsed.packets()[0],
        RtcpPacket::ReceiverReport(rr) if rr.report_blocks().is_empty()
    ));
    assert!(matches!(
        &reparsed.packets()[1],
        RtcpPacket::SourceDescription(sdes)
            if matches!(sdes, RtcpSourceDescriptionPacket { .. })
                && sdes.get_cname_of(local_ssrc).as_deref() == Some("srv")
    ));
    assert!(matches!(
        &reparsed.packets()[2],
        RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Pli(_))
    ));

    // Minimal feedback must not disturb rr_tx_count, periodic deadline, or loss interval.
    assert_eq!(
        engine
            .inspect_inbound_track(local_ssrc, Some(remote_ssrc), t0)
            .unwrap()
            .rr_tx_count,
        0
    );
    assert_eq!(engine.poll_track_rtcp_timeout(local_ssrc), deadline_before);

    // Subsequent periodic report still observes the full loss interval (1/3).
    let report = engine
        .build_rtcp_report(local_ssrc, t0 + Duration::from_millis(500), Vec::new())
        .unwrap()
        .unwrap();
    let rr = match &report.packets()[0] {
        RtcpPacket::ReceiverReport(rr) => rr,
        other => panic!("expected RR, got {other:?}"),
    };
    assert_eq!(rr.report_blocks().len(), 1);
    assert_eq!((rr.report_blocks()[0].fraction_lost * 256.0) as u8, 85);
    assert_eq!(
        engine
            .inspect_inbound_track(local_ssrc, Some(remote_ssrc), t0)
            .unwrap()
            .rr_tx_count,
        1
    );

    // Explicit on_incoming_rtcp rejects empty and non-RFC-5761 payloads instead of Incomplete.
    assert!(engine.on_incoming_rtcp(&[], t0).is_err());
    assert!(
        engine
            .on_incoming_rtcp(&[0x80, 0x00, 0x00, 0x00], t0)
            .is_err()
    );

    // With rtcp_rsize enabled, unregistered sender still returns Ok(None),
    // registered sender produces 1 packet, and unaligned TWCC(P=0) + RR is accepted.
    engine.set_rtcp_rsize(true);
    assert!(
        engine
            .build_feedback_packet(0xDEAD_BEEF, pli.clone())
            .unwrap()
            .is_none()
    );
    let reduced = engine
        .build_feedback_packet(local_ssrc, pli)
        .unwrap()
        .unwrap();
    assert_eq!(reduced.packets().len(), 1);

    let rr_bytes =
        RtcpPacket::ReceiverReport(RtcpReceiverReport::builder().ssrc(remote_ssrc).build())
            .encode_to_bytes()
            .unwrap();
    let mut twcc_plus_rr = vec![
        0x8f, 205, 0x00, 0x05, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x02, 0x00, 0x10, 0x00,
        0x01, 0x00, 0x00, 0x01, 0x07, 0x20, 0x01, 0x04, 0x00,
    ];
    twcc_plus_rr.extend_from_slice(&rr_bytes);
    let (decoded, _) = engine.on_incoming_rtcp(&twcc_plus_rr, t0).unwrap();
    assert_eq!(decoded.packets().len(), 2);
    assert_eq!(
        engine
            .inspect_outbound_track(local_ssrc, t0)
            .unwrap()
            .rr_rx_count,
        1
    );
}
