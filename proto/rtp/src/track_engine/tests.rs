use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use rtp_formats::{
    header::RtpHeaderBuilder,
    rtcp::{
        receiver_report::RtcpReceiverReport, report_block::ReportBlock,
        sdes::RtcpSourceDescriptionPacket, simple_ntp::SimpleShortNtp,
    },
};
use wire_codec::WireEncode;

use super::*;

#[test]
fn receiver_track_emits_periodic_rtcp_rr_even_when_publisher_sends_zero_rtcp() {
    let t0 = Instant::now();
    let wall0 = UNIX_EPOCH + Duration::from_secs(1_750_000_000);
    let anchor = ClockAnchor::new(t0, wall0);

    let mut track = RtpTrackEngine::new_with_jitter(
        0xAAAA_0001,
        90_000,
        16, // Low SDP b=AS:16 kbps audio/video must never panic on rtcp_bw=0!
        Some("yams-rtsp".into()),
        0,
        anchor,
        1.0,
    )
    .with_codec(96, "H264");

    // Feed 10 RTP packets (drop seq=5 to verify loss accounting in Receiver Report!)
    for seq in [1u16, 2, 3, 4, 6, 7, 8, 9, 10] {
        let hdr = RtpHeaderBuilder::new(96u8.try_into().unwrap())
            .sequence_number(seq)
            .timestamp(u32::from(seq) * 3000)
            .ssrc(0xBBBB_0002)
            .build();
        let pkt = RtpTrivialPacket::new(hdr, Bytes::from_static(&[0x65, 0x88, 0x84]));
        track.on_inbound_rtp_packet(t0 + Duration::from_millis(u64::from(seq) * 33), &pkt);
    }

    // Before initial RTCP deadline (2500ms at jitter=1.0), poll_rtcp returns None
    let first_deadline = track.poll_timeout();
    assert_eq!(first_deadline, t0 + Duration::from_millis(2500));
    assert!(
        track
            .poll_rtcp(t0 + Duration::from_millis(2499), 1.0)
            .unwrap()
            .is_none()
    );

    // At deadline, periodic RR fires deterministically without any inbound RTCP!
    let compound = track
        .poll_rtcp(first_deadline, 1.0)
        .unwrap()
        .expect("periodic RR must fire");
    let rr = compound
        .packets()
        .iter()
        .find_map(|p| match p {
            RtcpPacket::ReceiverReport(rr) => Some(rr),
            _ => None,
        })
        .expect("compound must contain ReceiverReport");
    assert_eq!(rr.sender_ssrc, 0xAAAA_0001);
    assert_eq!(rr.report_blocks().len(), 1);
    assert_eq!(rr.report_blocks()[0].ssrc, 0xBBBB_0002);
    assert_eq!(rr.report_blocks()[0].cumulative_packet_lost, 1);

    // Subsequent non-initial RTCP deadline advances by 5000ms (at jitter=1.0)
    assert!(track.poll_timeout() >= first_deadline + Duration::from_millis(5000));
    let snap = track.inspect_inbound(None, first_deadline);
    assert_eq!(snap.rr_tx_count, 1);
    assert_eq!(snap.cumulative_lost, 1);
}

#[test]
fn receiver_report_commits_only_prepared_interval_after_successful_write() {
    let start = Instant::now();
    let mut track = RtpTrackEngine::new_with_jitter(
        1,
        90_000,
        100_000,
        None,
        0,
        ClockAnchor::new(start, SystemTime::now()),
        1.0,
    );
    let feed = |track: &mut RtpTrackEngine, seq: u16| {
        let header = RtpHeaderBuilder::new(96u8.try_into().unwrap())
            .sequence_number(seq)
            .timestamp(u32::from(seq) * 3_000)
            .ssrc(2)
            .build();
        track.on_inbound_rtp_packet(
            start + Duration::from_millis(u64::from(seq)),
            &RtpTrivialPacket::new(header, Bytes::from_static(&[1])),
        );
    };
    for seq in 1..=4 {
        feed(&mut track, seq);
    }
    let due = start + Duration::from_millis(5);
    let first = track.prepare_report(due, 1.0, vec![]).unwrap();
    feed(&mut track, 6);
    feed(&mut track, 7);
    let now = start + Duration::from_millis(8);
    assert_eq!(track.inspect_inbound(None, now).rr_tx_count, 0);
    track.finish_report(first, now, true);
    let second = track.prepare_report(now, 1.0, vec![]).unwrap();
    let loss = second
        .packet
        .packets()
        .iter()
        .find_map(|packet| match packet {
            RtcpPacket::ReceiverReport(rr) => Some(rr.report_blocks()[0].fraction_lost),
            _ => None,
        })
        .unwrap();
    assert!((loss - 1.0 / 3.0).abs() < 1e-6);
    track.finish_report(second, now, false);
    assert_eq!(track.inspect_inbound(None, now).rr_tx_count, 1);
    assert_eq!(track.poll_timeout(), now + Duration::from_millis(100));
}

#[test]
fn sender_track_emits_sr_with_anchored_ntp_and_computes_rtt_from_rr() {
    let t0 = Instant::now();
    let wall0 = SystemTime::now();
    let anchor = ClockAnchor::new(t0, wall0);

    let mut track = RtpTrackEngine::new_with_jitter(
        0x1111_2222,
        90_000,
        2_000_000,
        Some("yams-sender".into()),
        64,
        anchor,
        1.0,
    )
    .with_codec(96, "VP9");

    let mut sent_bytes = 0;
    for seq in 1..=5u16 {
        let hdr = RtpHeaderBuilder::new(96u8.try_into().unwrap())
            .sequence_number(seq)
            .timestamp(u32::from(seq) * 3000)
            .ssrc(0x1111_2222)
            .build();
        let pkt = RtpTrivialPacket::new(hdr, Bytes::from_static(&[1, 2, 3, 4]));
        sent_bytes += pkt.encoded_len() as u64;
        track.on_outbound_rtp(t0 + Duration::from_millis(u64::from(seq) * 33), &pkt);
    }

    // The RTP session keeps its own accounting, independent of observer features.
    let sent = track.inspect_outbound(t0 + Duration::from_millis(500));
    assert_eq!(sent.bytes_tx, sent_bytes);
    assert!(sent.bitrate_kbps > 0.);
    let expired = track.inspect_outbound(t0 + Duration::from_secs(9));
    assert_eq!(expired.bytes_tx, sent_bytes);
    assert_eq!(expired.bitrate_kbps, 0.);

    let sr_time = t0 + Duration::from_millis(2500);
    let sr_compound = track
        .poll_rtcp(sr_time, 1.0)
        .unwrap()
        .expect("SR must fire");
    assert!(
        sr_compound
            .packets()
            .iter()
            .any(|p| matches!(p, RtcpPacket::SenderReport(_)))
    );

    let lsr = SimpleShortNtp::from(anchor.wall_at(sr_time));
    let dlsr = 6554; // ~100ms in 1/65536s units
    let rr_time = sr_time + Duration::from_millis(145); // ~45ms RTT

    let rb = ReportBlock::builder()
        .ssrc(0x1111_2222)
        .fraction_lost(0.0)
        .cumulative_packet_lost(0)
        .highest_sequence_number_received(5)
        .last_sr(lsr)
        .delay_since_last_sr(dlsr)
        .build();
    let rr = RtcpReceiverReport::builder()
        .ssrc(0x3333_4444)
        .report_block(rb)
        .unwrap()
        .build();
    let sdes = RtcpSourceDescriptionPacket::builder()
        .cname(0x3333_4444, "viewer".to_owned())
        .unwrap()
        .build()
        .unwrap();
    let peer_compound = RtcpCompoundPacket::builder()
        .packet(RtcpPacket::ReceiverReport(rr))
        .packet(RtcpPacket::SourceDescription(sdes))
        .build()
        .unwrap();
    let raw_rtcp = peer_compound.encode_to_bytes().unwrap();

    let (_, events) = track.on_inbound_rtcp_bytes(rr_time, &raw_rtcp).unwrap();
    assert!(events.is_empty());

    let snap = track.inspect_outbound(rr_time);
    assert_eq!(snap.sr_tx_count, 1);
    assert_eq!(snap.rr_rx_count, 1);
    let rtt = snap.rtt_ms.expect("RTT computed");
    assert!(
        (35.0..55.0).contains(&rtt),
        "expected ~45ms RTT, got {rtt}ms"
    );
}
