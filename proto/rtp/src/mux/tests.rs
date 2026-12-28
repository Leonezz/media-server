use std::time::{Duration, SystemTime};

use bytes::Bytes;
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
fn sender_reports_keep_a_shared_media_epoch_through_replay_and_clock_wraps() {
    use crate::clock::{RemoteClock, SenderTimeline};

    const VIDEO: u32 = 11;
    const AUDIO: u32 = 12;
    const RTX: u32 = 13;
    const OTHER: u32 = 14;
    let t0 = Instant::now();
    // One second before the February 2036 NTP era rollover.
    let wall = std::time::UNIX_EPOCH + Duration::from_secs(2_085_978_495);
    let mut mux = RtpMuxedEngine::with_clock_anchor(ClockAnchor::new(t0, wall));
    mux.add_track(VIDEO, 90_000, 2_000_000, Some("source".into()), 16);
    mux.add_track(AUDIO, 48_000, 128_000, Some("source".into()), 16);
    mux.add_track(OTHER, 48_000, 128_000, Some("unrelated".into()), 16);
    mux.configure_outbound_rtx(
        VIDEO,
        RTX,
        97u8.try_into().unwrap(),
        90_000,
        Some("source".into()),
    );
    let make = |ssrc, timestamp| {
        RtpTrivialPacket::new(
            RtpHeaderBuilder::new(96u8.try_into().unwrap())
                .ssrc(ssrc)
                .sequence_number(1)
                .timestamp(timestamp)
                .build(),
            Bytes::from_static(&[1, 2, 3, 4]),
        )
    };
    let mut source = SenderTimeline::default();
    let video = make(VIDEO, u32::MAX - 499);
    let audio = make(AUDIO, 0x7134_3456);
    let rtx = make(RTX, video.header.timestamp);
    mux.set_sender_clock(
        VIDEO,
        source.sample(t0, 8_000_000_000, video.header.timestamp),
    );
    mux.set_sender_clock(
        AUDIO,
        source.sample(
            t0 + Duration::from_millis(320),
            8_017_000_000,
            audio.header.timestamp,
        ),
    );
    // Preparing a packet cannot turn an RR into an SR.
    assert!(!mux.has_sent_rtp(VIDEO));
    let report = |mux: &mut RtpMuxedEngine, ssrc, at| {
        mux.build_rtcp_report(ssrc, at, vec![]).unwrap().unwrap()
    };
    assert!(matches!(
        report(&mut mux, VIDEO, t0).packets()[0],
        RtcpPacket::ReceiverReport(_)
    ));
    mux.on_outgoing_rtp(&video, t0 + Duration::from_millis(11));
    mux.on_outgoing_rtp(&audio, t0 + Duration::from_millis(420));
    mux.on_outgoing_rtp(
        &make(OTHER, audio.header.timestamp),
        t0 + Duration::from_millis(420),
    );
    mux.on_outgoing_rtx(VIDEO, &rtx, t0 + Duration::from_millis(800));
    let before_wrap = t0 + Duration::from_millis(900);
    let after_wrap = t0 + Duration::from_millis(1_220);
    let v_sr = report(&mut mux, VIDEO, before_wrap);
    let rtx_sr = report(&mut mux, RTX, before_wrap);
    let a_sr = report(&mut mux, AUDIO, after_wrap);
    let ts = |pkt: &RtcpCompoundPacket| {
        let RtcpPacket::SenderReport(sr) = &pkt.packets()[0] else {
            panic!("missing SR")
        };
        sr.sender_info.rtp_timestamp
    };
    assert_eq!(ts(&v_sr), video.header.timestamp.wrapping_add(81_000));
    assert_eq!(ts(&rtx_sr), ts(&v_sr));
    assert_eq!(ts(&a_sr), audio.header.timestamp.wrapping_add(57_744));
    let mut v = RemoteClock::new(Some(VIDEO), 90_000);
    let mut a = RemoteClock::new(Some(AUDIO), 48_000);
    let expires = after_wrap + Duration::from_secs(1);
    v.observe_startup(&v_sr, expires); // report before first AU
    v.sample(VIDEO, video.header.timestamp, 0);
    a.sample(AUDIO, audio.header.timestamp, 0);
    a.observe_startup(&rtx_sr, expires);
    assert_eq!(a.phase_ns(&v), None);
    a.observe_startup(&a_sr, expires);
    assert!(a.phase_ns(&v).unwrap().abs_diff(17_000_000) <= 1);
    assert!(v.phase_ns(&a).unwrap().abs_diff(-17_000_000) <= 1);

    // A source change and an old report must not reuse a previous identity.
    a.sample(OTHER, audio.header.timestamp, 0);
    a.observe_startup(&a_sr, expires);
    assert_eq!(a.phase_ns(&v), None);
    a.observe_startup(&report(&mut mux, OTHER, after_wrap), expires);
    assert_eq!(a.phase_ns(&v), None);

    let seconds = 48 * 3600u64;
    let later = report(&mut mux, VIDEO, t0 + Duration::from_secs(seconds));
    assert_eq!(
        ts(&later),
        video
            .header
            .timestamp
            .wrapping_add((seconds * 90_000) as u32)
    );
}

#[test]
fn sender_reports_do_not_round_a_fractional_picture_interval_twice() {
    use crate::clock::{RemoteClock, SenderTimeline};

    const VIDEO: u32 = 41;
    const AUDIO: u32 = 42;
    // Third interval of a 24000/1001 Hz sequence. Packetizing PTS
    // 125.125 ms rounds 11261.25 video ticks to 11261. A report 94 us
    // later must still use the original timebase, not 11261 + round(8.46).
    let t0 = Instant::now();
    let at = t0 + Duration::from_micros(125_219);
    let mut mux = RtpMuxedEngine::with_clock_anchor(ClockAnchor::new(t0, SystemTime::UNIX_EPOCH));
    mux.add_track(VIDEO, 90_000, 2_000_000, Some("source".into()), 16);
    mux.add_track(AUDIO, 48_000, 128_000, Some("source".into()), 16);
    let mut source = SenderTimeline::default();
    let mut send = |ssrc, sequence, timestamp, pts, now| {
        let packet = RtpTrivialPacket::new(
            RtpHeaderBuilder::new(96u8.try_into().unwrap())
                .ssrc(ssrc)
                .sequence_number(sequence)
                .timestamp(timestamp)
                .build(),
            Bytes::from_static(&[1]),
        );
        mux.set_sender_clock(ssrc, source.sample(now, pts, timestamp));
        mux.on_outgoing_rtp(&packet, now);
    };
    send(VIDEO, 1, 0, 0, t0);
    send(
        VIDEO,
        2,
        11_261,
        125_125_000,
        t0 + Duration::from_micros(125_125),
    );
    send(AUDIO, 1, 0, 0, at);
    let sr = |mux: &mut RtpMuxedEngine, ssrc, at| {
        mux.build_rtcp_report(ssrc, at, vec![]).unwrap().unwrap()
    };
    let video = sr(&mut mux, VIDEO, at);
    let audio = sr(&mut mux, AUDIO, at);
    let timestamp = |report: &RtcpCompoundPacket| {
        let RtcpPacket::SenderReport(sr) = &report.packets()[0] else {
            panic!("missing SR")
        };
        sr.sender_info.rtp_timestamp
    };
    assert_eq!(timestamp(&video), 11_270);
    assert_eq!(timestamp(&audio), 6_011);
    let mut v = RemoteClock::new(Some(VIDEO), 90_000);
    let mut a = RemoteClock::new(Some(AUDIO), 48_000);
    v.sample(VIDEO, 0, 0);
    a.sample(AUDIO, 0, 125_219_000);
    let expires = at + Duration::from_secs(1);
    v.observe_startup(&video, expires);
    a.observe_startup(&audio, expires);
    assert_eq!(a.phase_against_committed_ns(&v), Some(-125_219_000));

    // A genuine layer splice at the same media time changes the mapping.
    // A delayed report after the splice must use its new RTP coordinates.
    mux.set_sender_clock(VIDEO, source.sample(at, 125_125_000, 11_400));
    assert_eq!(
        timestamp(&sr(&mut mux, VIDEO, at + Duration::from_secs(1))),
        101_408
    );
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

fn nack_history(
    mux: &mut RtpMuxedEngine,
    now: Instant,
    media_ssrc: u32,
    lost: &[u16],
) -> (bool, Vec<RtpTrivialPacket>) {
    let nack = RtcpNackPacket::new(99, media_ssrc, NackEntry::from_sequence_numbers(lost));
    let raw = RtcpCompoundPacket::builder()
        .packet(RtcpPacket::TransportFeedback(RtcpFeedbackPacket::Nack(
            nack,
        )))
        .build_reduced()
        .unwrap()
        .encode_to_bytes()
        .unwrap();
    let (_, mut events) = mux.on_incoming_rtcp(&raw, now).unwrap();
    let RtpFeedbackEvent::Nack {
        retransmit_packets,
        is_rtx,
        ..
    } = events.pop().unwrap()
    else {
        panic!("expected NACK");
    };
    (is_rtx, retransmit_packets)
}

fn history_packet(ssrc: u32, seq: u16, pt: u8, payload: &'static [u8]) -> RtpTrivialPacket {
    let header = RtpHeaderBuilder::new(pt.try_into().unwrap())
        .ssrc(ssrc)
        .sequence_number(seq)
        .timestamp(90_000)
        .marker(true)
        .build();
    RtpTrivialPacket::new(header, Bytes::from_static(payload)).with_padding(0)
}

#[test]
fn red_history_preserves_wire_reports_and_plain_nacks_across_rtx_reconfiguration() {
    let now = Instant::now();
    let mut mux = RtpMuxedEngine::new();
    mux.set_rtcp_rsize(true);
    mux.add_track(11, 90_000, 1_000_000, Some("source".into()), 16);
    mux.set_track_codec(11, 96, iana_formats::media_types::SUBTYPE_H264);
    let wire = history_packet(11, 10, 116, &[96, 0x65, 0x88, 0x84]);
    mux.on_outgoing_rtp(&wire, now);
    let report = mux.build_rtcp_report(11, now, vec![]).unwrap().unwrap();
    let RtcpPacket::SenderReport(sr) = &report.packets()[0] else {
        panic!("missing sender report");
    };
    assert_eq!(sr.sender_info.sender_packet_count, 1);
    assert_eq!(sr.sender_info.sender_octet_count, 4);
    let assert_plain = |mux: &mut RtpMuxedEngine| {
        let (is_rtx, packets) = nack_history(mux, now, 11, &[10]);
        assert!(!is_rtx);
        assert_eq!(packets.len(), 1);
        assert_eq!(
            packets[0].encode_to_bytes().unwrap(),
            wire.encode_to_bytes().unwrap()
        );
    };
    assert_plain(&mut mux);
    let configure = |mux: &mut RtpMuxedEngine| {
        mux.configure_outbound_rtx(11, 12, 97u8.try_into().unwrap(), 90_000, None);
    };
    configure(&mut mux);
    assert!(nack_history(&mut mux, now, 11, &[10]).1.is_empty());
    mux.set_outbound_rtx_red(11, 116);
    let (is_rtx, packets) = nack_history(&mut mux, now, 11, &[10]);
    assert!(is_rtx);
    assert_eq!(packets.len(), 1);
    assert_eq!(packets[0].header.sequence_number, 1);
    assert_eq!(&packets[0].payload[..], &[0, 10, 0x65, 0x88, 0x84]);
    mux.clear_outbound_rtx(11);
    assert!(!mux.has_track(12));
    assert_plain(&mut mux);
    configure(&mut mux);
    assert!(nack_history(&mut mux, now, 11, &[10]).1.is_empty());
    let snapshot = mux.inspect_outbound_track(11, now).unwrap();
    assert_eq!(snapshot.history_buffered_pkts, 1);
    assert_eq!(snapshot.packets_tx, 1);
    assert_eq!(
        (snapshot.retransmitted_pkts, snapshot.rtx_packets_tx),
        (0, 0)
    );
}

#[test]
fn red_rtx_skips_malformed_parity_and_unassociated_payloads_before_allocating_sequences() {
    let now = Instant::now();
    let mut mux = RtpMuxedEngine::new();
    mux.set_rtcp_rsize(true);
    mux.add_track(11, 90_000, 1_000_000, None, 16);
    mux.set_track_codec(11, 96, iana_formats::media_types::SUBTYPE_H264);
    mux.configure_outbound_rtx(11, 12, 97u8.try_into().unwrap(), 90_000, None);
    mux.set_outbound_rtx_red(11, 116);
    for packet in [
        history_packet(11, 10, 116, &[117, 0x01]),  // RED parity
        history_packet(11, 11, 116, &[0x80 | 117]), // truncated block header
        history_packet(11, 12, 116, &[96]),         // empty primary
        history_packet(11, 13, 116, &[96, 0x65]),
        history_packet(11, 14, 116, &[98, 0x41]), // wrong inner PT
        history_packet(11, 15, 115, &[96, 0x65]), // unnegotiated RED PT
        history_packet(11, 16, 117, &[0x01]),     // bare parity
        history_packet(11, 17, 96, &[0x41]),
        // Redundant one-byte block followed by the primary H.264 payload.
        history_packet(11, 18, 116, &[0x80 | 117, 0, 0, 1, 96, 0xaa, 0x61]),
    ] {
        mux.on_outgoing_rtp(&packet, now);
    }
    let (is_rtx, packets) = nack_history(&mut mux, now, 11, &[10, 11, 12, 13, 14, 15, 16, 17, 18]);
    assert!(is_rtx);
    assert_eq!(packets.len(), 3);
    for (packet, (seq, osn, media)) in
        packets
            .iter()
            .zip([(1, 13, 0x65), (2, 17, 0x41), (3, 18, 0x61)])
    {
        assert_eq!(packet.header.ssrc, 12);
        assert_eq!(packet.header.payload_type(), 97);
        assert_eq!(packet.header.sequence_number, seq);
        assert_eq!(packet.header.timestamp, 90_000);
        assert!(packet.header.marker);
        assert_eq!(&packet.payload[..], &[0, osn, media]);
    }
}

#[test]
fn discarded_rtx_expires_only_committed_losses_and_cannot_seed_early_repair() {
    use rtp_formats::{codec::rtx::wrap_rtx_packet, packet::sequencer::RtpTrivialSequencer};

    let now = Instant::now();
    let (local, source, rtx) = (1, 2, 3);
    let mut mux = RtpMuxedEngine::new();
    for ssrc in [local, source] {
        mux.add_track(ssrc, 90_000, 512_000, None, 32);
    }
    mux.configure_inbound_rtx(local, 97, Some(rtx));
    let media = |sequence| {
        let header = RtpHeaderBuilder::new(96u8.try_into().unwrap())
            .ssrc(source)
            .sequence_number(sequence)
            .build();
        RtpTrivialPacket::new(header, Bytes::from_static(b"data"))
    };
    let mut window = RtpTrivialSequencer::new_realtime(8);
    for seq in [10, 12] {
        mux.record_incoming_primary(&media(seq), now);
        window.enqueue(media(seq)).unwrap();
        window.try_dump();
    }
    let receive = |mux: &mut RtpMuxedEngine, window: &RtpTrivialSequencer, osn, seq| {
        let packet = wrap_rtx_packet(&media(osn), 97u8.try_into().unwrap(), rtx, seq);
        mux.process_inbound_rtx(local, Some(source), 96, &packet, now, |s| {
            window.repair_slot(s)
        })
    };
    // OSN 44 is outside this reorder window but close enough for the loss
    // detector to remember it as an early repair if admission is bypassed.
    assert!(matches!(
        receive(&mut mux, &window, 44, 1),
        InboundRtxResult::Discarded
    ));
    assert!(mux.has_pending_loss(source));
    window.skip_next_gap();
    assert!(matches!(
        receive(&mut mux, &window, 11, 2),
        InboundRtxResult::Discarded
    ));
    assert!(!mux.has_pending_loss(source));
    mux.record_incoming_primary(&media(45), now);
    let nack = mux.build_nack_at(local, source, now).unwrap();
    assert!(nack.lost_sequence_numbers().contains(&44));
    let stats = mux.inspect_inbound_track(local, Some(source), now).unwrap();
    assert_eq!((stats.rtx_packets_rx, stats.rtx_repaired_pkts), (2, 0));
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
