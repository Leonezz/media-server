use wire_codec::WireDecode;

use super::*;
use crate::rtcp::RtcpPacket;

#[test]
fn unknown_application_feedback_keeps_the_complete_fci() {
    // PSFB format 15 also carries application feedback unrelated to REMB.
    for fci in [b"REMB".as_slice(), b"TESTdata"] {
        let mut raw = vec![
            0x8f,
            206,
            0,
            2 + (fci.len() / 4) as u8,
            0,
            0,
            0,
            1,
            0,
            0,
            0,
            2,
        ];
        raw.extend_from_slice(fci);
        let packet = RtcpPacket::decode_exact(&raw[..]).unwrap();
        assert!(matches!(
            &packet,
            RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Unknown {
                sender_ssrc: 1, media_ssrc: 2, fci: bytes, ..
            }) if bytes.as_ref() == fci
        ));
        assert_eq!(packet.encode_to_bytes().unwrap().as_ref(), raw);
    }
}

#[test]
fn incomplete_fci_entries_retain_format_specific_errors() {
    for (payload_type, count, name, width) in [
        (
            RtcpPayloadType::TransportLayerFeedback,
            RTPFB_FMT_NACK,
            "nack",
            4,
        ),
        (
            RtcpPayloadType::PayloadSpecificFeedback,
            PSFB_FMT_FIR,
            "fir",
            8,
        ),
    ] {
        let header = RtcpCommonHeader {
            payload_type,
            count,
            version: 2,
            padding: false,
            length: 3,
        };
        let mut reader = ByteReader::from_slice(&[0; 11]);
        let err = RtcpFeedbackPacket::decode_with(&mut reader, header).unwrap_err();
        assert!(matches!(
            err,
            RtpError::InvalidRtcpFeedback(message)
                if message == format!("{name} fci length must be a multiple of {width}, got 3")
        ));
    }
}

#[test]
fn truncated_twcc_fields_keep_wire_cause_and_fci_offset() {
    use wire_codec::{WireCodecError, WireInspect};
    use yams_diagnostics::{Diagnostic, DiagnosticReport, find_source};

    // Complete RTCP packets with a missing chunk, a short run of small deltas,
    // or one byte left for a large delta following a small one.
    for (count, tail, field, offset, needed, remaining) in [
        (1, &[][..], "twcc.status_chunk", 8, 2, 0),
        (3, &[0x20, 3, 4, 5], "twcc.small_delta", 12, 1, 0),
        (2, &[0xd8, 0, 4, 5], "twcc.large_delta", 11, 2, 1),
    ] {
        let mut raw = vec![0x8f, 205, 0, 4 + (tail.len() / 4) as u8];
        raw.extend_from_slice(b"PRIVATE!");
        raw.extend_from_slice(&[0, 0, 0, count, 0, 0, 0, 0]);
        raw.extend_from_slice(tail);
        let inspected = RtcpPacket::inspect_slice(&raw);
        assert!(inspected.tree.find_by_path("body.fci").is_some());
        for err in [
            RtcpPacket::decode_exact(&raw[..]).unwrap_err(),
            inspected.parsed.unwrap_err(),
        ] {
            assert!(matches!(err, RtpError::TruncatedTwcc { .. }));
            let source = find_source::<WireCodecError>(&err).expect("TWCC wire cause");
            assert!(matches!(source, WireCodecError::UnexpectedEof {
                needed: n, remaining: r, unit: "bytes", ..
            } if (*n, *r) == (needed, remaining)));
            let reason = err.diagnostic().unwrap();
            assert_eq!(reason.origin(), source.diagnostic().unwrap().origin());
            let report = DiagnosticReport::capture(&err).with_fallback(reason);
            assert_eq!(report.code(), "wire.unexpected_eof");
            assert!(!report.truncated());
            let text = report.to_string();
            assert!(text.contains(&format!("needed={needed} remaining={remaining} unit=bytes")));
            assert!(text.contains(&format!("field={field}")));
            assert!(text.contains(&format!("fci_offset={offset}")));
            assert!(!format!("{text} {err} {err:?}").contains("PRIVATE"));
        }
    }
}

#[test]
fn twcc_header_and_padding_follow_the_current_status_list() {
    let mut packet = RtcpTwccPacket::new(1, 2, 3, 4, 5, Vec::new());
    assert_eq!(packet.header.length, 4);
    assert!(!packet.header.padding);
    packet
        .statuses
        .push(TwccPacketStatus::ReceivedSmallDelta(9));
    let wire = packet.encode_to_bytes().unwrap();
    assert_eq!(wire.len(), 24);
    assert_eq!(&wire[..4], &[0xaf, 205, 0, 5]);
    assert_eq!(&wire[20..], &[0xa0, 0, 9, 1]);
    assert_eq!(
        RtcpCommonHeader::decode_prefix(&wire[..]).unwrap().0,
        packet.get_header()
    );
}

#[test]
fn test_nack_entry_pack_and_expand() {
    let lost = vec![100, 101, 103, 116, 120, 121];
    let entries = NackEntry::from_sequence_numbers(&lost);
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].pid, 100);
    assert_eq!(entries[1].pid, 120);

    let expanded: Vec<u16> = entries
        .iter()
        .flat_map(|e| e.lost_sequence_numbers())
        .collect();
    assert_eq!(expanded, lost);
}

#[test]
fn test_nack_pli_fir_roundtrip() {
    let nack = RtcpPacket::TransportFeedback(RtcpFeedbackPacket::Nack(RtcpNackPacket::new(
        0x1111_2222,
        0x3333_4444,
        NackEntry::from_sequence_numbers(&[500, 502, 505]),
    )));
    let buf = nack.encode_to_bytes().unwrap();
    let decoded = RtcpPacket::decode_exact(buf).unwrap();
    match decoded {
        RtcpPacket::TransportFeedback(RtcpFeedbackPacket::Nack(p)) => {
            assert_eq!(p.sender_ssrc, 0x1111_2222);
            assert_eq!(p.media_ssrc, 0x3333_4444);
            assert_eq!(p.lost_sequence_numbers(), vec![500, 502, 505]);
        }
        other => panic!("expected NACK, got {:?}", other),
    }

    let pli = RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Pli(RtcpPliPacket::new(
        0xAAAA_BBBB,
        0xCCCC_DDDD,
    )));
    let buf = pli.encode_to_bytes().unwrap();
    let decoded = RtcpPacket::decode_exact(buf).unwrap();
    match decoded {
        RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Pli(p)) => {
            assert_eq!(p.sender_ssrc, 0xAAAA_BBBB);
            assert_eq!(p.media_ssrc, 0xCCCC_DDDD);
        }
        other => panic!("expected PLI, got {:?}", other),
    }

    let fir = RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Fir(RtcpFirPacket::new(
        0x0102_0304,
        0x0506_0708,
        vec![FirEntry {
            ssrc: 0x0506_0708,
            seq_nr: 7,
        }],
    )));
    let buf = fir.encode_to_bytes().unwrap();
    let decoded = RtcpPacket::decode_exact(buf).unwrap();
    match decoded {
        RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Fir(p)) => {
            assert_eq!(p.entries.len(), 1);
            assert_eq!(p.entries[0].seq_nr, 7);
        }
        other => panic!("expected FIR, got {:?}", other),
    }

    let remb = RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Remb(RtcpRembPacket::new(
        0x1234_5678,
        4_000_000,
        vec![0xABCD_EF01],
    )));
    let buf = remb.encode_to_bytes().unwrap();
    let decoded = RtcpPacket::decode_exact(buf).unwrap();
    match decoded {
        RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Remb(p)) => {
            assert_eq!(p.sender_ssrc, 0x1234_5678);
            assert_eq!(p.ssrcs, vec![0xABCD_EF01]);
            // Bitrate mantissa/exp rounding is within 1% of 4_000_000
            assert!((3_960_000..=4_040_000).contains(&p.bitrate_bps));
        }
        other => panic!("expected REMB, got {:?}", other),
    }
}

#[test]
fn test_twcc_feedback_roundtrip_all_chunk_types_and_padding() {
    let mut statuses = Vec::new();
    for i in 0..16u8 {
        statuses.push(TwccPacketStatus::ReceivedSmallDelta(i * 2));
    }
    statuses.push(TwccPacketStatus::NotReceived);
    statuses.push(TwccPacketStatus::ReceivedSmallDelta(4));
    statuses.push(TwccPacketStatus::NotReceived);
    statuses.push(TwccPacketStatus::ReceivedSmallDelta(8));
    statuses.push(TwccPacketStatus::ReceivedLargeOrNegativeDelta(-40));
    statuses.push(TwccPacketStatus::ReceivedLargeOrNegativeDelta(400));
    statuses.push(TwccPacketStatus::NotReceived);
    statuses.push(TwccPacketStatus::ReceivedSmallDelta(12));

    let twcc_pkt =
        RtcpTwccPacket::new(0x1111_2222, 0x3333_4444, 65530, -12345, 7, statuses.clone());
    let rtcp = RtcpPacket::TransportFeedback(RtcpFeedbackPacket::Twcc(twcc_pkt));
    let buf = rtcp.encode_to_bytes().unwrap();
    assert_eq!(buf.len() % 4, 0, "RTCP packet must be 32-bit aligned");

    let mut reader = ByteReader::from_bytes(buf);
    let hdr = RtcpCommonHeader::decode(&mut reader).unwrap();
    assert_eq!(hdr.payload_type, RtcpPayloadType::TransportLayerFeedback);
    assert_eq!(hdr.count, RTPFB_FMT_TWCC);

    let decoded = RtcpPacket::decode_with(&mut reader, hdr).unwrap();
    match decoded {
        RtcpPacket::TransportFeedback(RtcpFeedbackPacket::Twcc(p)) => {
            assert_eq!(p.sender_ssrc, 0x1111_2222);
            assert_eq!(p.media_ssrc, 0x3333_4444);
            assert_eq!(p.base_sequence_number, 65530);
            assert_eq!(p.reference_time, -12345);
            assert_eq!(p.feedback_packet_count, 7);
            assert_eq!(p.statuses, statuses);
        }
        other => panic!("expected TWCC, got {:?}", other),
    }
}

#[test]
fn oversized_feedback_counts_and_invalid_time_leave_output_untouched() {
    use crate::rtcp::compound_packet::RtcpCompoundPacket;
    use tokio_util::bytes::BytesMut;

    let mut twcc = RtcpTwccPacket::new(1, 2, 3, 4, 5, Vec::new());
    twcc.statuses = vec![TwccPacketStatus::NotReceived; usize::from(u16::MAX) + 1];
    for packet in [
        RtcpPacket::TransportFeedback(RtcpFeedbackPacket::Twcc(twcc)),
        RtcpPacket::TransportFeedback(RtcpFeedbackPacket::Twcc(RtcpTwccPacket::new(
            1,
            2,
            3,
            8_388_608,
            5,
            vec![],
        ))),
        RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Remb(RtcpRembPacket::new(
            1,
            2000,
            vec![2; 256],
        ))),
    ] {
        let mut output = BytesMut::from(&b"prefix"[..]);
        assert!(packet.encode(&mut ByteWriter::new(&mut output)).is_err());
        assert_eq!(&output[..], b"prefix");
        assert!(
            RtcpCompoundPacket::builder()
                .packet(packet)
                .build_reduced()
                .is_err()
        );
    }
}

#[test]
fn padded_pli_reencodes_with_current_length_and_retains_inspection_fields() {
    use wire_codec::WireInspect;
    let wire = [0xa1, 206, 0, 3, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 4];
    let report = RtcpPacket::inspect_slice(&wire);
    assert!(
        report
            .tree
            .find_by_path("body.unpadded.sender_ssrc")
            .is_some()
    );
    let canonical = report.parsed.unwrap().encode_to_bytes().unwrap();
    assert_eq!(&canonical[..4], &[0x81, 206, 0, 2]);
    assert!(RtcpPacket::decode_exact(canonical).is_ok());
}
