//! Independent wire examples for VSF TR-06-1:2020 §§5.3.2.1–5.3.2.2.

use std::time::{Duration, Instant};

use bytes::Bytes;
use rtp_formats::{
    header::{PayloadType, RtpHeaderBuilder},
    packet::RtpTrivialPacket,
    rtcp::{RtcpPacket, compound_packet::RtcpCompoundPacket},
};
use wire_codec::{WireDecode, WireEncode};

use crate::{MP2T_PAYLOAD_TYPE, RistAction, RistProfile, RistSessionConfig, RistSessionEngine};

const MEDIA: u32 = 0x1020_3040;
// Empty RR + SDES(CNAME "a"), both referring to the receiver, not the media source.
const REPORT: &[u8] = b"\x80\xc9\0\x01\x99\x99\0\0\x81\xca\0\x02\x99\x99\0\0\x01\x01a\0";
// One range. PT 204, length = 2 + 1, media SSRC and name, then (50, 1).
const RANGE: &[u8] = b"\x80\xcc\0\x03\x10\x20\x30\x40RIST\0\x32\0\x01";

fn engine(now: Instant, sender_ssrc: u32) -> RistSessionEngine {
    RistSessionEngine::new(
        RistSessionConfig::new(RistProfile::Simple, sender_ssrc),
        50,
        now,
    )
}

fn sender(now: Instant) -> RistSessionEngine {
    let mut tx = engine(now, MEDIA);
    for stamp in 50..=52 {
        tx.send_ts_payload(Bytes::from_static(b"ts"), stamp, now)
            .unwrap();
    }
    tx
}

fn media(seq: u16) -> Bytes {
    let header = RtpHeaderBuilder::new(PayloadType::try_from(MP2T_PAYLOAD_TYPE).unwrap())
        .ssrc(MEDIA)
        .sequence_number(seq)
        .build();
    RtpTrivialPacket::new(header, Bytes::from_static(b"ts"))
        .encode_to_bytes()
        .unwrap()
}

fn retransmitted(actions: Vec<RistAction>) -> Vec<u16> {
    actions
        .into_iter()
        .map(|action| {
            let RistAction::SendRtp(bytes) = action else {
                panic!("expected a repair")
            };
            let packet = RtpTrivialPacket::decode_exact(bytes).unwrap();
            assert_eq!(packet.header.ssrc, MEDIA | 1);
            assert_eq!(
                packet.header.timestamp,
                u32::from(packet.header.sequence_number)
            );
            assert_eq!(&packet.payload[..], b"ts");
            packet.header.sequence_number
        })
        .collect()
}

#[test]
fn independent_range_request_standalone_and_compound_match_either_media_lsb() {
    let now = Instant::now();
    for prefix in [&[][..], REPORT] {
        for bit in [0, 1] {
            let mut tx = sender(now);
            let mut request = RANGE.to_vec();
            request[7] |= bit;
            let wire = [prefix, request.as_slice()].concat().into();
            assert_eq!(
                retransmitted(tx.on_rtcp_datagram(wire, now).unwrap()),
                [50, 51]
            );
        }
    }
}

#[test]
fn wrong_header_ssrc_cannot_be_replaced_by_the_first_range() {
    let now = Instant::now();
    let mut tx = sender(now);
    // A foreign APP SSRC followed by two ranges, the first encoded as the
    // local media SSRC by coincidence. Neither range is for this sender.
    let foreign = &b"\x80\xcc\0\x04\x50\x60\x70\x80RIST\x10\x20\x30\x40\0\x32\0\x01"[..];
    let wire = [REPORT, foreign].concat().into();
    assert!(tx.on_rtcp_datagram(wire, now).unwrap().is_empty());
    assert_eq!(tx.rexmit_packets, 0);
}

#[test]
fn bitmask_nack_keeps_both_ssrc_fields_and_uses_blp_not_range_length() {
    let now = Instant::now();
    let mut tx = sender(now);
    // A Generic NACK has both sender and media SSRC fields. PID=50, BLP=2
    // requests 50 and 52. The media SSRC may carry the retransmit bit.
    let bitmask = &b"\x81\xcd\0\x03\x99\x99\0\0\x10\x20\x30\x41\0\x32\0\x02"[..];
    let wire = [REPORT, bitmask].concat().into();
    assert_eq!(
        retransmitted(tx.on_rtcp_datagram(wire, now).unwrap()),
        [50, 52]
    );
}

#[test]
fn emitted_range_has_exact_standard_bytes_after_rr_and_sdes() {
    let now = Instant::now();
    let mut rx = engine(now, 0x9999_0000);
    rx.on_rtp_datagram(media(49), now).unwrap();
    let actions = rx.on_rtp_datagram(media(52), now).unwrap();
    let [RistAction::SendRtcp(wire)] = &actions[..] else {
        panic!("expected one NACK")
    };
    let compound = RtcpCompoundPacket::decode_exact(wire.clone()).unwrap();
    let [
        RtcpPacket::ReceiverReport(rr),
        RtcpPacket::SourceDescription(_),
        RtcpPacket::App(app),
    ] = compound.packets()
    else {
        panic!("expected RR, SDES and APP");
    };
    assert_eq!(rr.sender_ssrc, 0x9999_0000);
    assert_eq!(&app.encode_to_bytes().unwrap()[..], RANGE);
    assert!(wire.ends_with(RANGE));
}

#[test]
fn segmented_range_requests_cover_every_gap_in_complete_compound_packets() {
    let now = Instant::now();
    let mut rx = engine(now, 0x9999_0000);
    rx.on_rtp_datagram(media(100), now).unwrap();
    rx.on_rtp_datagram(media(136), now).unwrap();
    for seq in (102..136).step_by(2) {
        rx.on_rtp_datagram(media(seq), now).unwrap();
    }
    let actions = rx.poll(now + Duration::from_millis(25)).unwrap();
    assert_eq!(actions.len(), 2);
    let mut missing = Vec::new();
    for action in actions {
        let RistAction::SendRtcp(raw) = action else {
            panic!("expected an RTCP datagram")
        };
        let compound = RtcpCompoundPacket::decode_exact(raw).unwrap();
        let [_, _, RtcpPacket::App(app)] = compound.packets() else {
            panic!("expected APP")
        };
        assert_eq!(app.ssrc, MEDIA);
        let (ranges, tail) = app.payload.as_chunks::<4>();
        assert!(tail.is_empty());
        assert!((1..=16).contains(&ranges.len()));
        assert_eq!(usize::from(app.header.length), 2 + ranges.len());
        for &[hi, lo, a, b] in ranges {
            assert_eq!([a, b], [0, 0]);
            missing.push(u16::from_be_bytes([hi, lo]));
        }
    }
    assert_eq!(missing, (101u16..136).step_by(2).collect::<Vec<_>>());
}

#[test]
fn malformed_range_tail_rejects_the_compound_before_any_retransmit() {
    let now = Instant::now();
    let mut tx = sender(now);
    let empty = &b"\x80\xcc\0\x02\x10\x20\x30\x40RIST"[..];
    // A full 16-bit span reaches the repair budget before the bad tail.
    let full_span = &b"\x80\xcc\0\x03\x10\x20\x30\x40RIST\0\x32\xff\xff"[..];
    for valid in [RANGE, full_span] {
        let wire = [REPORT, valid, empty].concat().into();
        assert!(tx.on_rtcp_datagram(wire, now).is_err());
        assert_eq!(tx.rexmit_packets, 0);
    }
    let wire = [REPORT, RANGE].concat().into();
    assert_eq!(
        retransmitted(tx.on_rtcp_datagram(wire, now).unwrap()),
        [50, 51]
    );
}
