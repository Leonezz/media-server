use super::*;
use crate::{
    errors::{ReassemblyError, RtpError},
    header::{RtpHeader, RtpHeaderBuilder, RtpHeaderExtension},
    packet::{
        RtpTrivialPacket,
        packetizer::{
            RtpPacketizerItem, RtpPacketizerVideoItem, RtpTrivialPacketPacketizer,
            RtpTrivialPacketizerVvcItem,
        },
        sequencer::{ReassemblyBudget, RtpBufferItem, RtpBufferVideoItem, RtpBufferedSequencer},
    },
    payload_types::{RTP_ENCODING_H266, RtpVideoCodec},
};
use bytes::{Bytes, BytesMut};
use codec_vvc::{VvcNalUnit, VvcNaluHeader, VvcNaluType};
use wire_codec::{
    BitHit, BitPos, ByteReader, ByteWriter, NodeStatus, PayloadProgress, SyntaxTree, SyntaxValue,
    TextInspect, WireDecode, WireDecodeWith, WireEncode, WireInspectWith,
};

const AUD: &[u8] = &[0, 0xa1, 0x98];
const IDR: &[u8] = &[0, 0x39, 0xc1, 0xa6, 0x60];
const EOS: &[u8] = &[0, 0xa9];
const IN_ORDER: VvcDonMode = VvcDonMode::InOrder;
const DONL: VvcDonMode = VvcDonMode::Donl;

fn header() -> RtpHeader {
    RtpHeaderBuilder::new(96.try_into().unwrap())
        .ssrc(42)
        .sequence_number(u16::MAX)
        .timestamp(90_000)
        .marker(true)
        .build()
}

fn nal(raw: &[u8]) -> VvcNalUnit {
    VvcNalUnit::decode_exact(raw).unwrap()
}

fn filler(size: usize) -> VvcNalUnit {
    let mut raw = vec![0xff; size];
    raw[size - 1] = 0x80;
    VvcNalUnit::try_new(VvcNaluHeader::new(VvcNaluType::FdNut), raw.into()).unwrap()
}

fn assert_coverage(tree: &SyntaxTree, len: usize) {
    assert!(tree.diagnostics.is_empty(), "{tree}");
    assert!(!tree.output_budget_exhausted);
    assert_eq!(tree.root().unwrap().span.byte_range(), 0..len);
    for node in &tree.nodes {
        assert_eq!(node.status, NodeStatus::Ok, "{tree}");
        let mut next = node.span.start;
        let mut children = tree
            .nodes
            .iter()
            .filter(|n| n.parent == Some(node.id) && n.span.effective_bits != 0)
            .peekable();
        if children.peek().is_some() {
            for child in children {
                assert_eq!(child.span.start, next, "{tree}");
                next = child.span.end;
            }
            assert_eq!(next, node.span.end, "{tree}");
        }
    }
}

fn roundtrip(raw: &[u8], mode: VvcDonMode) -> (VvcRtpPacket, SyntaxTree) {
    let report = VvcRtpPacket::inspect_slice_with(raw, mode);
    let value = report.parsed.unwrap();
    assert_coverage(&report.tree, raw.len());
    assert_eq!(value.encode_to_bytes().unwrap(), raw);
    for i in 1..raw.len() {
        let mut split = std::collections::VecDeque::with_capacity(raw.len());
        let pad = split.capacity() - i;
        split.resize(pad, 0);
        split.extend(&raw[..i]);
        split.drain(..pad);
        split.extend(&raw[i..]);
        assert_eq!(split.as_slices(), raw.split_at(i));
        assert_eq!(VvcRtpPacket::decode_with_exact(split, mode).unwrap(), value);
    }
    (value, report.tree)
}

fn assert_invalid(raw: &[u8], mode: VvcDonMode) -> SyntaxTree {
    let input = Bytes::copy_from_slice(raw);
    let (report, rest) = VvcRtpPacket::inspect_prefix_with(input.clone(), mode);
    let mut plain = ByteReader::from_bytes(input);
    let error = VvcRtpPacket::decode_with(&mut plain, mode).unwrap_err();
    assert_eq!(report.parsed.unwrap_err().to_string(), error.to_string());
    assert_eq!(plain.into_inner(), rest, "{raw:?}");
    assert!(!report.tree.diagnostics.is_empty(), "{raw:?}");
    report.tree
}

#[test]
fn single_and_ap_use_one_donl_and_keep_physical_nal_positions() {
    let (single, tree) = roundtrip(&[0, 0xa1, 0x12, 0x34, 0x98], DONL);
    assert_eq!(single.payload, VvcRtpPayload::Single(nal(AUD)));
    assert_eq!(single.decoding_order_number(0), Some(0x1234));
    assert_eq!(single.decoding_order_number(1), None);
    let don = tree.find_by_path("donl").unwrap();
    assert_eq!(don.span.byte_range(), 2..4);
    assert_eq!(tree.node_at_bit(BitPos::new(3, 7)), BitHit::Node(don.id));
    assert_eq!(
        tree.find_by_path("ebsp_payload").unwrap().span.byte_range(),
        4..5
    );
    assert_eq!(roundtrip(AUD, IN_ORDER).0.donl, None);
    roundtrip(EOS, IN_ORDER);

    // Layer 4 at TID 2 followed by layer 0 at TID 1. The AP header uses
    // the two minima. The second size immediately follows the first NAL.
    let raw = &[0, 0xe1, 0xff, 0xff, 0, 3, 4, 0xa2, 0x98, 0, 2, 0, 0xa9];
    let (ap, tree) = roundtrip(raw, DONL);
    assert_eq!(ap.decoding_order_number(0), Some(u16::MAX));
    assert_eq!(ap.decoding_order_number(1), Some(0));
    assert_eq!(ap.decoding_order_number(2), None);
    let size = tree.find_by_path("aggregation_unit[1].nalu_size").unwrap();
    assert_eq!(
        size.desc.semantics.quantity,
        Some(wire_codec::FieldQuantity::PayloadBytes)
    );
    assert_eq!(
        size.desc.semantics.domain,
        Some(wire_codec::ValueDomain::Numeric)
    );
    let form = tree.find_by_path("payload_kind").unwrap();
    assert_eq!(form.value_info().unwrap().label, "AP");
    assert_eq!(
        form.desc
            .semantics
            .values
            .unwrap()
            .lookup(29)
            .unwrap()
            .label,
        "FU"
    );
    assert!(form.desc.semantics.values.unwrap().lookup(30).is_none());
    assert_eq!(size.span.byte_range(), 9..11);
    assert_eq!(size.value, SyntaxValue::UInt(2));
    assert_eq!(tree.node_at_bit(BitPos::new(10, 0)), BitHit::Node(size.id));
    let payload = tree.find_by_path("aggregation_unit[1].vvc_nalu").unwrap();
    let bound = tree.length_bound(size.id).unwrap();
    assert_eq!(tree.length_bounds.len(), 2);
    assert_eq!(bound.payload, payload.id);
    assert_eq!(tree.length_bound(payload.id), Some(bound));
    assert_eq!(bound.progress, PayloadProgress::Consumed(2));
    let embedded = tree
        .find_by_path("aggregation_unit[0].vvc_nalu.nalu_header.nuh_layer_id")
        .unwrap();
    assert_eq!(embedded.span.start, BitPos::new(6, 2));
    assert_eq!(embedded.span.end, BitPos::new(7, 0));
    assert_eq!(embedded.value, SyntaxValue::UInt(4));
    for end in 0..raw.len() {
        assert_invalid(&raw[..end], DONL);
    }
    // RFC 9328 Figure 8 has no DOND octet before the second length.
    let mut extra_difference = raw.to_vec();
    extra_difference.insert(9, 0);
    assert_invalid(&extra_difference, DONL);
}

#[test]
fn ap_length_rejects_short_headers_before_attempting_the_payload() {
    for raw in [&[0, 0xe1, 0, 0][..], &[0, 0xe1, 0, 1], &[0, 0xe1, 0, 1, 0]] {
        let tree = assert_invalid(raw, IN_ORDER);
        let node = tree.find_by_path("aggregation_unit[0].nalu_size").unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(node.span.byte_range(), 2..4);
        assert_eq!(tree.diagnostics.len(), 1);
        assert_eq!(tree.diagnostics[0].node_id, node.id);
        assert!(tree.length_bounds.is_empty());
        assert!(tree.find_by_path("aggregation_unit[0].vvc_nalu").is_none());
    }
    let tree = assert_invalid(&[0, 0xe1, 0, 3, 0, 0xa1], IN_ORDER);
    let payload = tree.find_by_path("aggregation_unit[0].vvc_nalu").unwrap();
    assert_eq!(payload.status, NodeStatus::Truncated);
    assert_eq!(payload.span.byte_range(), 4..6);
    let bound = tree.length_bound(payload.id).unwrap();
    assert_eq!(bound.progress, PayloadProgress::ShortBy(1));
    let tree = assert_invalid(&[0, 0xe1, 0, 2, 0, 0xe1], IN_ORDER);
    let kind = tree
        .find_by_path("aggregation_unit[0].vvc_nalu.nalu_header.nal_unit_type")
        .unwrap();
    assert_eq!(kind.status, NodeStatus::Invalid);
    assert_eq!(tree.diagnostics[0].node_id, kind.id);
    assert_eq!(tree.length_bounds[0].progress, PayloadProgress::Consumed(2));
}

#[test]
fn fu_has_five_type_bits_and_donl_only_at_start() {
    let (start, tree) = roundtrip(&[3, 0xe9, 0x87, 0x12, 0x34, 0xc1], DONL);
    assert_eq!(start.donl, Some(0x1234));
    let kind = tree.find_by_path("fu_header.fu_type").unwrap();
    assert_eq!(kind.value, SyntaxValue::UInt(7));
    assert_eq!(kind.span.start, BitPos::new(2, 3));
    assert_eq!(kind.span.end, BitPos::new(3, 0));
    assert_eq!(tree.node_at_bit(kind.span.start), BitHit::Node(kind.id));
    let (end, tree) = roundtrip(&[3, 0xe9, 0x67, 0xa6, 0x60], DONL);
    assert!(tree.find_by_path("donl").is_none());
    let VvcRtpPayload::Fragment(fu) = end.payload else {
        panic!()
    };
    assert!(!fu.start && fu.end && fu.picture_end);
    assert_eq!(fu.data, &IDR[3..]);
    assert_eq!(fu.fu_type, VvcNaluType::IdrWRadl);
    assert_eq!(fu.layer_id.get(), 3);
    assert_eq!(
        tree.find_by_path("fu_header.picture_end")
            .unwrap()
            .span
            .start,
        BitPos::new(2, 2)
    );
    for end in 0..6 {
        assert_invalid(&[3, 0xe9, 0x87, 0x12, 0x34, 0xc1][..end], DONL);
    }
}

#[test]
fn rejects_malformed_types_sizes_flags_and_nested_packets() {
    for raw in [
        &[0x80, 0xa1, 0x98][..],
        &[0x40, 0xa1, 0x98],
        &[0, 0xf1],
        &[0, 0xf9],
        &[0, 0xe1],
        &[0, 0xe1, 0, 1, 0],
        &[0, 0xe1, 0, 2, 0, 0xa9],
        &[0, 0xe1, 0, 2, 0, 0xe1, 0, 2, 0, 0xa9],
        &[0, 0xe1, 0, 2, 0, 0xe9, 0, 2, 0, 0xa9],
        &[1, 0xe1, 0, 2, 0, 0xa9, 0, 2, 0, 0xb1],
        &[0, 0xe2, 0, 2, 0, 0xa9, 0, 2, 0, 0xb1],
        &[0, 0xe9, 0xc7, 1],
        &[0, 0xe9, 0x27, 1],
        &[0, 0xe9, 0x79, 1],
        &[0, 0xe9, 0x9c, 1],
        &[0, 0xe9, 0x9d, 1],
        &[0, 0xe9, 0x9e, 1],
        &[0, 0xe9, 0x87],
        &[0, 0xea, 0x87, 1],
    ] {
        assert_invalid(raw, IN_ORDER);
    }
    let bad = assert_invalid(&[0, 0xe9, 0xc7, 1], IN_ORDER);
    assert_eq!(
        bad.find_by_path("fu_header.end").unwrap().status,
        NodeStatus::Invalid
    );
    let short = assert_invalid(&[0, 0xe9, 0x87, 1], DONL);
    assert_eq!(
        short.find_by_path("donl").unwrap().status,
        NodeStatus::Truncated
    );
    let mut dst = BytesMut::from(&b"prefix"[..]);
    let packet = VvcRtpPacket {
        donl: None,
        payload: VvcRtpPayload::Aggregation(vec![nal(AUD), filler(u16::MAX as usize)]),
    };
    assert!(packet.encode(&mut ByteWriter::new(&mut dst)).is_err());
    assert_eq!(&dst[..], b"prefix");
}

#[test]
fn deferred_payload_errors_mark_the_outer_header_bit_not_an_embedded_copy() {
    for (raw, field, start, end) in [
        (
            &[1, 0xe1, 0, 2, 0, 0xa9, 0, 2, 0, 0xb1][..],
            "nuh_layer_id",
            BitPos::new(0, 2),
            BitPos::new(1, 0),
        ),
        (
            &[0, 0xe2, 0, 2, 0, 0xa9, 0, 2, 0, 0xb1],
            "nuh_temporal_id_plus1",
            BitPos::new(1, 5),
            BitPos::new(2, 0),
        ),
        (
            &[0x40, 0xa1, 0x98],
            "nuh_reserved_zero_bit",
            BitPos::new(0, 1),
            BitPos::new(0, 2),
        ),
        (
            &[0, 0xf1],
            "nal_unit_type",
            BitPos::new(1, 0),
            BitPos::new(1, 5),
        ),
    ] {
        let tree = assert_invalid(raw, IN_ORDER);
        let node = tree.find_by_path(&format!("nalu_header.{field}")).unwrap();
        assert_eq!(node.status, NodeStatus::Invalid, "{tree}");
        assert_eq!((node.span.start, node.span.end), (start, end));
        assert_eq!(tree.node_at_bit(start), BitHit::Node(node.id));
        assert_eq!(tree.diagnostics.len(), 1, "{tree}");
        assert_eq!(tree.diagnostics[0].node_id, node.id);
        assert_eq!(tree.diagnostics[0].span, node.span);
        if let Some(embedded) =
            tree.find_by_path(&format!("aggregation_unit[0].vvc_nalu.nalu_header.{field}"))
        {
            assert_eq!(embedded.status, NodeStatus::Ok);
        }
    }
}

#[test]
fn packetizes_mtu_exactly_with_csrc_extension_wrap_and_marker() {
    let ext = RtpHeaderExtension::try_new(0x4321, Bytes::from_static(&[1, 2, 3, 4])).unwrap();
    let h = RtpHeaderBuilder::new(96.try_into().unwrap())
        .sequence_number(u16::MAX)
        .marker(true)
        .timestamp(42)
        .csrc(7)
        .unwrap()
        .extension(ext)
        .build();
    let units = [nal(AUD), nal(EOS), filler(35), nal(IDR)];
    let mut tx = VvcPacketizer::try_new(IN_ORDER).unwrap();
    let mut rx = VvcDepacketizer::try_new(IN_ORDER).unwrap();
    let mtu = h.encoded_len() + 11;
    let packets = tx.packetize(&h, mtu, &units).unwrap();
    assert_eq!(packets.len(), 7);
    assert_eq!(packets[0].encoded_len(), mtu);
    assert_eq!(
        packets[0].payload,
        &[0, 0xe1, 0, 3, 0, 0xa1, 0x98, 0, 2, 0, 0xa9][..]
    );
    assert_eq!(packets[1].header.sequence_number, 0);
    for (i, packet) in packets.iter().enumerate() {
        let bytes = packet.encode_to_bytes().unwrap();
        assert!(bytes.len() <= mtu);
        let parsed = RtpTrivialPacket::decode_exact(bytes).unwrap();
        assert_eq!(parsed.header.timestamp, 42);
        assert_eq!(parsed.header.csrcs(), &[7]);
        assert_eq!(parsed.header.extension(), h.extension());
        assert_eq!(parsed.header.marker, i + 1 == packets.len());
        let actual = rx.push(&parsed).unwrap();
        if parsed.header.marker {
            assert_eq!(actual.unwrap(), units);
        } else {
            assert!(actual.is_none());
        }
    }
    assert!(matches!(
        tx.packetize(&h, h.encoded_len() + 3, &units),
        Err(RtpError::MTUTooSmall(_))
    ));
    assert_eq!(
        tx.packetize(&h, h.encoded_len() + 3, &units[..1]).unwrap()[0].payload,
        AUD
    );
    assert!(tx.packetize(&h, mtu, &[]).is_err());
}

#[test]
fn slice_first_fu_has_one_donl_and_marks_the_later_prefix() {
    // RFC 9328 Figures 9 and 10. At six payload bytes the first FU has
    // room for one byte, the next for three. P belongs to the last FU,
    // while M belongs to the AUD that follows the slice in transmission.
    let h = RtpHeaderBuilder::new(96.try_into().unwrap())
        .sequence_number(u16::MAX)
        .timestamp(42)
        .ssrc(7)
        .csrc(19)
        .unwrap()
        .extension(RtpHeaderExtension::try_new(0x4321, Bytes::from_static(&[1, 2, 3, 4])).unwrap())
        .build();
    let units = [nal(AUD), nal(&[0, 0x39, 0xc1, 0xa6, 0x60, 0x12, 0x80])];
    let mut tx = VvcPacketizer::new(VvcSendMode::slice_first(16).unwrap(), u16::MAX);
    let mtu = h.encoded_len() + 6;
    assert!(matches!(
        tx.packetize(&h, mtu - 1, &units),
        Err(RtpError::MTUTooSmall(_))
    ));
    let packets = tx.packetize(&h, mtu, &units).unwrap();
    let expected: &[&[u8]] = &[
        &[0, 0xe9, 0x87, 0, 0, 0xc1],
        &[0, 0xe9, 0x07, 0xa6, 0x60, 0x12],
        &[0, 0xe9, 0x67, 0x80],
        &[0, 0xa1, 0xff, 0xff, 0x98],
    ];
    assert_eq!(packets.len(), expected.len());
    for (i, (packet, &raw)) in packets.iter().zip(expected).enumerate() {
        assert_eq!(packet.payload, raw);
        assert!(packet.encoded_len() <= mtu);
        assert_eq!(
            packet.header.sequence_number,
            u16::MAX.wrapping_add(i as u16)
        );
        assert_eq!(packet.header.timestamp, 42);
        assert_eq!(packet.header.csrcs(), &[19]);
        assert_eq!(packet.header.extension(), h.extension());
        assert_eq!(packet.header.marker, i == 3);
    }
    // Number NALs, never RTP packets. A later AU may consist of a bare slice.
    let [next]: [_; 1] = tx
        .packetize(&h, mtu + 1, &[nal(IDR)])
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(next.payload, &[0, 0x39, 0, 1, 0xc1, 0xa6, 0x60][..]);
    assert!(next.header.marker);
}

#[test]
fn slice_first_aggregates_only_consecutive_dons_at_the_exact_mtu() {
    // Independently specified header/size/data bytes for an AP, a slice
    // and its preceding prefix. The AP crosses DON 65535 -> 0 implicitly.
    let units = [
        nal(AUD),
        nal(&[0, 0xb9, 42, 1, 7, 0x80]),
        nal(&[0, 0xb9, 42, 1, 8, 0x80]),
        nal(IDR),
    ];
    let h = header();
    let mtu = h.encoded_len() + 17;
    let mode = VvcSendMode::slice_first(11).unwrap();
    let packets = VvcPacketizer::new(mode, u16::MAX)
        .packetize(&h, mtu, &units)
        .unwrap();
    assert_eq!(packets.len(), 3);
    assert_eq!(
        packets[0].payload,
        &[
            0, 0xe1, 0xff, 0xff, 0, 3, 0, 0xa1, 0x98, 0, 6, 0, 0xb9, 42, 1, 7, 0x80
        ][..]
    );
    assert_eq!(packets[0].encoded_len(), mtu);
    assert_eq!(packets[1].payload, &[0, 0x39, 0, 2, 0xc1, 0xa6, 0x60][..]);
    assert_eq!(packets[2].payload, &[0, 0xb9, 0, 1, 42, 1, 8, 0x80][..]);
    assert_eq!(
        packets.iter().map(|p| p.header.marker).collect::<Vec<_>>(),
        [false, false, true]
    );
    let singles = VvcPacketizer::new(mode, u16::MAX)
        .packetize(&h, mtu - 1, &units)
        .unwrap();
    assert_eq!(singles.len(), 4);
    assert_eq!(singles[0].payload, &[0, 0xa1, 0xff, 0xff, 0x98][..]);
    assert_eq!(singles[1].payload, &[0, 0xb9, 0, 0, 42, 1, 7, 0x80][..]);
}

#[test]
fn slice_first_rejects_unrealizable_declarations_and_keeps_the_don_on_error() {
    let mut h = header();
    let mode = VvcSendMode::slice_first(8).unwrap();
    let mut tx = VvcPacketizer::new(mode, 100);
    for nals in [vec![nal(IDR)], vec![nal(AUD)]] {
        assert!(matches!(
            tx.packetize(&h, 1200, &nals),
            Err(RtpError::VvcConfiguration(_))
        ));
    }
    let pair = [nal(AUD), nal(IDR)];
    assert!(matches!(
        tx.packetize(&h, 1200, &[nal(AUD), nal(IDR), nal(IDR)]),
        Err(RtpError::VvcDepackBufferTooSmall {
            required: 10,
            declared: 8
        })
    ));
    let packets = tx.packetize(&h, 1200, &pair).unwrap();
    assert_eq!(packets[0].payload[2..4], [0, 101]);
    assert_eq!(packets[1].payload[2..4], [0, 100]);
    // The receiver still holds the five-byte slice, not the three-byte
    // AUD that was sent last. Two five-byte NALs exceed the declaration.
    assert!(matches!(
        tx.packetize(&h, 1200, &[nal(IDR)]),
        Err(RtpError::VvcDepackBufferTooSmall {
            required: 10,
            declared: 8
        })
    ));
    let next = tx.packetize(&h, 1200, &[nal(&[0, 1, 0x40])]).unwrap();
    assert_eq!(next[0].payload[2..4], [0, 102]);
    h.ssrc += 1;
    assert!(tx.packetize(&h, 1200, &[nal(IDR)]).is_err());
    let reset = tx.packetize(&h, 1200, &pair).unwrap();
    assert_eq!(reset[0].payload, packets[0].payload);
    h.set_payload_type(97.try_into().unwrap());
    assert!(tx.packetize(&h, 1200, &[nal(IDR)]).is_err());
}

#[test]
fn slice_first_reserves_the_full_first_fu_train_or_ap_before_the_previous_au_can_leave() {
    let mode = VvcSendMode::slice_first(64 * 1024).unwrap();
    let mut h = header();
    let mut tx = VvcPacketizer::new(mode, 0);
    let mtu = h.encoded_len() + 36;
    let mut large = vec![nal(AUD), nal(IDR)];
    large.resize(ReassemblyBudget::MAX_PACKETS - 1, filler(25));
    let packets = tx.packetize(&h, mtu, &large).unwrap();
    assert_eq!(packets.len(), ReassemblyBudget::MAX_PACKETS - 1);
    h.timestamp += 3000;
    h.sequence_number = h.sequence_number.wrapping_add(packets.len() as u16);
    // One packet remains available, but this first NAL needs a whole FU train.
    assert!(matches!(
        tx.packetize(&h, mtu, &[filler(90), nal(AUD), nal(IDR)]),
        Err(RtpError::ReorderCapacity)
    ));
    let next = tx.packetize(&h, mtu, &[nal(AUD), nal(IDR)]).unwrap();
    let mut rx = interleaving::Interleaved::new(limits(1, 64 * 1024));
    for packet in &packets {
        rx.receive(packet).unwrap();
        assert!(!rx.ready());
    }
    rx.receive(&next[0]).unwrap();
    assert_eq!(rx.pop().unwrap().units.unwrap(), large);
    rx.receive(&next[1]).unwrap();
    rx.finish();
    assert_eq!(rx.pop().unwrap().units.unwrap(), [nal(AUD), nal(IDR)]);

    // The packet cap is now distant, but an AP can consume more than
    // one of the remaining NAL descriptors before the receiver can pop.
    let mut tx = VvcPacketizer::new(mode, 0);
    let mut many = vec![nal(AUD), nal(IDR)];
    many.resize(MAX_NALUS - 1, filler(1));
    tx.packetize(&h, 1200, &many).unwrap();
    assert!(matches!(
        tx.packetize(&h, 1200, &[nal(AUD), filler(1), filler(1), nal(IDR)]),
        Err(RtpError::ReorderCapacity)
    ));
    assert!(tx.packetize(&h, 1200, &[nal(AUD), nal(IDR)]).is_ok());
}

#[test]
fn a_marked_single_nal_behind_a_cancelled_au_cannot_leave_early() {
    let mode = VvcSendMode::slice_first(64 * 1024).unwrap();
    let mut tx = VvcPacketizer::new(mode, 0);
    let mut h = header();
    let mtu = h.encoded_len() + 36;
    let mut large = vec![nal(AUD), nal(IDR)];
    large.resize(ReassemblyBudget::MAX_PACKETS - 1, filler(25));
    let mut batch = Vec::new();
    let mut packets = tx
        .packetize_with_handoff(&h, mtu, &large, Some(&mut batch))
        .unwrap();
    assert!(packets.pop().unwrap().header.marker);
    tx.discard_built(batch, packets.len().try_into().unwrap());
    h.timestamp += 3000;
    h.sequence_number = h.sequence_number.wrapping_add(packets.len() as u16);
    packets.extend(tx.packetize(&h, mtu, &[nal(IDR)]).unwrap());
    assert_eq!(packets.len(), ReassemblyBudget::MAX_PACKETS - 1);
    h.timestamp += 3000;
    h.sequence_number = h.sequence_number.wrapping_add(1);
    // One packet remains. Two single NALs would overflow before the
    // third new NAL arrives, but two members of one AP still fit.
    assert!(matches!(
        tx.packetize(&h, mtu, &[nal(IDR), filler(25)]),
        Err(RtpError::ReorderCapacity)
    ));
    let next = tx.packetize(&h, mtu, &[nal(IDR), nal(EOS)]).unwrap();
    assert_eq!(next.len(), 1);
    let mut rx = interleaving::Interleaved::new(limits(1, 64 * 1024));
    for packet in &packets {
        rx.receive(packet).unwrap();
        assert!(!rx.ready());
    }
    rx.receive(&next[0]).unwrap();
    assert!(matches!(
        rx.pop().unwrap().units,
        Err(RtpError::IncompleteAccessUnit(
            ReassemblyError::MissingMarker { .. }
        ))
    ));
    assert_eq!(rx.pop().unwrap().units.unwrap(), [nal(IDR)]);
    rx.finish();
    assert_eq!(rx.pop().unwrap().units.unwrap(), [nal(IDR), nal(EOS)]);
}

#[test]
fn slice_first_mode_round_trips_only_supported_sender_declarations() {
    for bytes in [0, 1, 3, ReassemblyBudget::MAX_BYTES as u32 + 1, u32::MAX] {
        assert!(VvcSendMode::slice_first(bytes).is_err());
    }
    let pictures = vtm_pictures();
    let config = pictures[0].config();
    assert!(RtpVvcFmtp::from_config(config, VvcSendMode::slice_first(114).unwrap()).is_err());
    for bytes in [171, ReassemblyBudget::MAX_BYTES as u32] {
        let mode = VvcSendMode::slice_first(bytes).unwrap();
        let params = RtpVvcFmtp::from_config(config, mode).unwrap();
        assert_eq!(params.sprop_max_don_diff, Some(1));
        assert_eq!(params.sprop_depack_buf_bytes, Some(bytes));
        let parsed: RtpVvcFmtp = params.to_string().parse().unwrap();
        assert_eq!(
            VvcSendMode::from_interleaving(parsed.interleaving().unwrap()).unwrap(),
            mode
        );
    }
    assert_eq!(VvcSendMode::default(), VvcSendMode::IN_ORDER);
    assert_eq!(
        RtpVvcFmtp::try_from(config).unwrap().sprop_max_don_diff,
        Some(0)
    );
    assert!(matches!(
        VvcSendMode::from_interleaving(Some(limits(2, 512))),
        Err(RtpError::VvcInterleavingUnsupported)
    ));
}

#[test]
fn picture_end_is_not_marker_and_loss_rejects_the_suffix() {
    let mut tx = VvcPacketizer::try_new(IN_ORDER).unwrap();
    let mut rx = VvcDepacketizer::try_new(IN_ORDER).unwrap();
    let units = [nal(IDR), nal(EOS)];
    let h = header();
    let packets = tx.packetize(&h, h.encoded_len() + 4, &units).unwrap();
    assert_eq!(packets.len(), 4);
    assert_eq!(packets[0].payload, &[0, 0xe9, 0x87, 0xc1][..]);
    assert_eq!(packets[1].payload, &[0, 0xe9, 0x07, 0xa6][..]);
    assert_eq!(packets[2].payload, &[0, 0xe9, 0x67, 0x60][..]);
    assert!(!packets[2].header.marker && packets[3].header.marker);
    for packet in &packets[..3] {
        assert!(rx.push(packet).unwrap().is_none());
    }
    assert_eq!(rx.push(&packets[3]).unwrap().unwrap(), units);
    rx.push(&packets[0]).unwrap();
    for packet in &packets[2..] {
        assert!(matches!(
            rx.push(packet),
            Err(RtpError::IncompleteAccessUnit(
                ReassemblyError::SequenceGap {
                    expected: 0,
                    received: 1
                }
            ))
        ));
    }
    let next = tx.packetize(&h, h.encoded_len() + 5, &units[..1]).unwrap();
    assert_eq!(rx.push(&next[0]).unwrap().unwrap(), units[..1]);
}

#[test]
fn fragmented_nals_cannot_cross_boundaries_or_budget() {
    let mut tx = VvcPacketizer::try_new(IN_ORDER).unwrap();
    let h = header();
    let packets = tx
        .packetize(&h, h.encoded_len() + 4, &[nal(IDR), nal(AUD)])
        .unwrap();
    for failure in 0..6 {
        let mut rx = VvcDepacketizer::try_new(IN_ORDER).unwrap();
        rx.push(&packets[0]).unwrap();
        let mut middle = packets[1].clone();
        match failure {
            0 => middle.header.marker = true,
            1 => middle.header.ssrc += 1,
            2 => middle.header.timestamp += 1,
            3 => middle.payload = Bytes::from_static(&[1, 0xe9, 7, 1]),
            4 => middle.payload = Bytes::from_static(AUD),
            _ => middle.payload = packets[0].payload.clone(),
        }
        assert!(rx.push(&middle).is_err());
        assert!(rx.push(&packets[2]).is_err());
        assert!(rx.push(&packets[3]).is_err());
    }
    let large = filler(ReassemblyBudget::MAX_PACKETS + 1);
    assert!(matches!(
        tx.packetize(&h, h.encoded_len() + 4, &[large]),
        Err(RtpError::IncompleteAccessUnit(
            ReassemblyError::PacketLimit { .. }
        ))
    ));
}

#[test]
fn fmtp_uses_vvc_defaults_ranges_parameter_sets_and_separate_don_mode() {
    assert_eq!(RTP_ENCODING_H266, "H266");
    assert_eq!(
        "h266".parse::<RtpVideoCodec>().unwrap(),
        RtpVideoCodec::H266
    );
    assert!("VVC".parse::<RtpVideoCodec>().is_err());
    assert_eq!(RtpVideoCodec::H266.clock_rate(), 90_000);
    let default: RtpVvcFmtp = "future=1".parse().unwrap();
    assert_eq!(default.effective_profile_id(), 1);
    assert_eq!(default.effective_level_id(), 51);
    assert!(!default.effective_tier_flag());
    assert_eq!(default.don_mode(), IN_ORDER);
    let text = "profile-id=127;tier-flag=1;sub-profile-id=AQIDBA,/////w;interop-constraints=gA==;level-id=51;sprop-sublayer-id=6;sprop-ols-id=256;recv-sublayer-id=5;recv-ols-id=255;max-recv-level-id=52;sprop-pps=AIEUwAeBACIKoA==;max-lsr=4294967296;max-fps=3000;sprop-max-don-diff=32767;sprop-depack-buf-bytes=4294967295;depack-buf-cap=1";
    let report = RtpVvcFmtp::inspect_text(text);
    let parsed = report.parsed.unwrap();
    assert_eq!(parsed, text.parse().unwrap());
    assert_eq!(parsed.to_string(), text);
    assert_eq!(parsed.sub_profile_id, [0x01020304, u32::MAX]);
    assert_eq!(
        parsed.sprop_pps[0].header().nal_unit_type,
        VvcNaluType::PpsNut
    );
    assert!(parsed.interop_constraints.as_ref().unwrap().frame_only());
    use media_standards::{VvcLevelIdc, VvcProfileIdc};
    use wire_codec::{InspectValues, ValueStatus};

    for (name, table, status) in [
        ("profile-id", VvcProfileIdc::TABLE, ValueStatus::Reserved),
        ("level-id", VvcLevelIdc::TABLE, ValueStatus::Assigned),
        (
            "max-recv-level-id",
            VvcLevelIdc::TABLE,
            ValueStatus::Reserved,
        ),
    ] {
        let node = report.tree.find_by_path(name).unwrap();
        assert_eq!(node.desc.semantics.values, Some(table));
        assert_eq!(node.value_info().unwrap().status, status);
    }
    let max = report.tree.find_by_path("sprop-max-don-diff").unwrap();
    assert_eq!(&text[max.span.byte_range()], "32767");
    assert_eq!(
        report.tree.node_at_bit(max.span.start),
        BitHit::Node(max.id)
    );
    assert_eq!(parsed.don_mode(), DONL);
    assert!(matches!(
        VvcPacketizer::try_new(DONL),
        Err(RtpError::VvcInterleavingUnsupported)
    ));
    assert!(matches!(
        VvcDepacketizer::try_new(DONL),
        Err(RtpError::VvcInterleavingUnsupported)
    ));
    assert!(!format!("{parsed:?}").contains("AIEUwAeBACIKoA=="));
}

#[test]
fn fmtp_rejects_duplicates_invalid_nals_missing_buffer_and_overflow() {
    for text in [
        "profile-id=128",
        "tier-flag=2",
        "level-id=256",
        "sprop-max-don-diff=32768",
        "sprop-max-don-diff=1;sprop-depack-buf-bytes=16;SPROP-MAX-DON-DIFF=0",
        "sprop-depack-buf-bytes=1;sprop-depack-buf-bytes=2",
        "sprop-max-don-diff=-1;sprop-depack-buf-bytes=16",
        "sprop-max-don-diff=1",
        "sprop-depack-buf-bytes=0;sprop-max-don-diff=1",
        "sprop-depack-buf-bytes=4294967296",
        "depack-buf-cap=0",
        "recv-ols-id=257",
        "sprop-sublayer-id=7",
        "recv-sublayer-id=7",
        "max-recv-level-id=256",
        "level-id=51;Level-ID=51",
        "interop-constraints=gQA=",
        "interop-constraints=gAA=",
        "sub-profile-id=AQIDBA==",
        "sprop-pps=AKE=",
        "sprop-pps=AKEy",
        "sprop-sps=AIEUwAeBACIKoA==",
        "sprop-pps=AIEUwAeBACIKoA==,",
        "sprop-pps=PRIVATE_BAD",
        "sprop-vps=",
        "sprop-dci",
        "max-lsr=0",
        "max-fps=0",
    ] {
        let err = text.parse::<RtpVvcFmtp>().unwrap_err();
        let report = RtpVvcFmtp::inspect_text(text);
        assert_eq!(
            report.parsed.unwrap_err().to_string(),
            err.to_string(),
            "{text}"
        );
        assert!(!report.tree.diagnostics.is_empty(), "{text}");
        assert!(!format!("{err:?}").contains("PRIVATE_BAD"));
    }
}

#[test]
fn rtsp_declarations_preserve_receiver_fields_without_negotiating_them() {
    use crate::codec::RtpFmtpSdpInspector;
    use sdp_formats::session::Sdp;
    use wire_codec::TextInspectWith;

    let minimal = "profile-id=1;level-id=51;max-fps=3000";
    let sdp = format!(
        "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=test\r\nt=0 0\r\n\
         m=video 0 RTP/AVP 117\r\na=rtpmap:117 H266/90000\r\na=fmtp:117 {minimal}\r\n"
    );
    let inspected = Sdp::inspect_text_with(&sdp, &RtpFmtpSdpInspector);
    inspected.parsed.unwrap();
    assert!(inspected.tree.diagnostics.is_empty());
    let fps = inspected
        .tree
        .find_by_path("media_description[0].attributes[1].fmtp.vvc_fmtp.max-fps")
        .unwrap();
    assert_eq!(&sdp[fps.span.byte_range()], "3000");
    assert_eq!(
        inspected.tree.node_at_bit(fps.span.start),
        BitHit::Node(fps.id)
    );

    let receiver = "recv-sublayer-id=1;recv-ols-id=2;max-recv-level-id=51;max-lsr=4294967296;max-fps=3000;depack-buf-cap=1";
    let all = format!("profile-id=1;level-id=51;{receiver}");
    for text in [minimal, all.as_str()] {
        let params = text.parse::<RtpVvcFmtp>().unwrap();
        assert_eq!(params.to_declarative_video_config().unwrap(), None);
        assert!(params.to_video_config().is_err());
        assert_eq!(params.to_string(), text);
    }
    let report = RtpVvcFmtp::inspect_text(&all);
    assert_eq!(report.parsed.unwrap(), all.parse().unwrap());
    for mapping in receiver.split(';') {
        let (field, token) = mapping.split_once('=').unwrap();
        let node = report.tree.find_by_path(field).unwrap();
        assert_eq!(&all[node.span.byte_range()], token);
        assert_eq!(
            report.tree.node_at_bit(node.span.start),
            BitHit::Node(node.id)
        );
    }
    let params = RtpVvcFmtp::try_from(vtm_pictures()[0].config()).unwrap();
    assert_eq!(params.sprop_max_don_diff, Some(0));
    assert!(params.interleaving().unwrap().is_none());
    let with_sets = format!("{params};{receiver}")
        .parse::<RtpVvcFmtp>()
        .unwrap();
    assert_eq!(
        with_sets.to_declarative_video_config().unwrap(),
        params.to_video_config().unwrap()
    );
    let interleaved = format!("{all};sprop-max-don-diff=1;sprop-depack-buf-bytes=16")
        .parse::<RtpVvcFmtp>()
        .unwrap();
    let binding = interleaved.declarative_binding().unwrap();
    assert_eq!(binding.config(), None);
    let limits = binding.interleaving().unwrap();
    assert_eq!(limits.max_don_diff(), 1);
    assert_eq!(limits.depack_buf_bytes(), 16);
    for declaration in [
        "sprop-max-don-diff=1;sprop-depack-buf-bytes=4294967295",
        "sprop-ols-id=1",
        "interop-constraints=wA==",
    ] {
        let parsed = format!("{all};{declaration}")
            .parse::<RtpVvcFmtp>()
            .unwrap();
        assert!(parsed.to_declarative_video_config().is_err());
    }
}

fn vvc_item(item: RtpTrivialPacketizerVvcItem) -> RtpPacketizerItem {
    RtpPacketizerItem::Video(RtpPacketizerVideoItem::Vvc(item))
}

fn limits(diff: u16, bytes: u32) -> VvcInterleaving {
    RtpVvcFmtp {
        sprop_max_don_diff: Some(diff),
        sprop_depack_buf_bytes: Some(bytes),
        ..Default::default()
    }
    .interleaving()
    .unwrap()
    .unwrap()
}

fn ordered_packet(sequence: u16, timestamp: u32, marker: bool, bytes: &[u8]) -> RtpTrivialPacket {
    let mut h = header();
    h.sequence_number = sequence;
    h.timestamp = timestamp;
    h.marker = marker;
    RtpTrivialPacket::new(h, Bytes::copy_from_slice(bytes))
}

#[test]
fn interleaving_limits_cover_raw_construction_and_local_capacity() {
    for (diff, bytes) in [
        (1, None),
        (1, Some(0)),
        (32768, Some(16)),
        (0, Some(ReassemblyBudget::MAX_BYTES as u32 + 1)),
        (1, Some(ReassemblyBudget::MAX_BYTES as u32 + 1)),
    ] {
        let params = RtpVvcFmtp {
            sprop_max_don_diff: Some(diff),
            sprop_depack_buf_bytes: bytes,
            ..Default::default()
        };
        assert!(params.interleaving().is_err());
        assert!(params.to_declarative_video_config().is_err());
    }
    let accepted = limits(32767, ReassemblyBudget::MAX_BYTES as u32);
    assert_eq!(accepted.max_don_diff(), 32767);
    assert_eq!(accepted.depack_buf_bytes(), ReassemblyBudget::MAX_BYTES);
    for text in [
        "sprop-depack-buf-bytes=0",
        "sprop-max-don-diff=0;sprop-depack-buf-bytes=512",
    ] {
        assert!(
            text.parse::<RtpVvcFmtp>()
                .unwrap()
                .interleaving()
                .unwrap()
                .is_none()
        );
    }
}

#[test]
fn interleaved_fu_keeps_start_don_and_marker_closes_transmission_only() {
    let mut rx = interleaving::Interleaved::new(limits(3, 64));
    rx.enable_lineage();
    // The suffix (DON 1) travels first, then a different picture, then
    // an IDR in fragments (DON 0). M is on the final FU in transmission.
    for packet in [
        ordered_packet(65534, 10, false, &[0, 0xa9, 0, 1]),
        ordered_packet(65535, 20, true, &[0, 0xa1, 0, 3, 0x98]),
        ordered_packet(0, 10, false, &[0, 0xe9, 0x87, 0, 0, 0xc1]),
        ordered_packet(1, 10, true, &[0, 0xe9, 0x67, 0xa6, 0x60]),
    ] {
        rx.receive(&packet).unwrap();
        assert!(!rx.ready());
    }
    rx.receive(&ordered_packet(
        2,
        30,
        true,
        &[0, 0xe1, 0, 4, 0, 3, 0, 0xa1, 0x98, 0, 2, 0, 0xa9],
    ))
    .unwrap();
    let item = rx.pop().unwrap();
    assert_eq!(item.first.sequence_number, 65534);
    assert_eq!(item.first.timestamp, 10);
    assert_eq!(item.sources.unwrap(), [65534, 0, 1]);
    assert_eq!(item.units.unwrap(), [nal(IDR), nal(EOS)]);
    assert!(!rx.ready());
    rx.finish();
    assert_eq!(rx.pop().unwrap().first.timestamp, 20);
    assert_eq!(rx.pop().unwrap().units.unwrap(), [nal(AUD), nal(EOS)]);
    assert!(rx.pop().is_none());
}

#[test]
fn repeated_dons_wrap_and_forward_skips_do_not_imply_missing_packets() {
    let mut rx = interleaving::Interleaved::new(limits(3, 64));
    let packet = |seq, ts, don: u16| {
        let [a, b] = don.to_be_bytes();
        ordered_packet(seq, ts, true, &[0, 0xa1, a, b, 0x98])
    };
    // Absolute DONs 0, -2, -2, 5. Equal values retain transmission order.
    for (seq, ts, don) in [(10, 30, 0), (11, 10, 65534), (12, 20, 65534)] {
        rx.receive(&packet(seq, ts, don)).unwrap();
        assert!(!rx.ready());
    }
    rx.receive(&packet(13, 40, 5)).unwrap();
    for expected in [10, 20, 30] {
        assert_eq!(rx.pop().unwrap().first.timestamp, expected);
    }
    assert!(!rx.ready());
    rx.finish();
    assert_eq!(rx.pop().unwrap().first.timestamp, 40);
    let mut rx = interleaving::Interleaved::new(limits(3, 64));
    rx.receive(&packet(1, 1, 10)).unwrap();
    rx.receive(&packet(2, 2, 8)).unwrap();
    assert!(matches!(
        rx.receive(&packet(3, 3, 6)),
        Err(RtpError::PayloadField {
            field: "vvc.don_diff",
            value: 4,
            max: 3,
            ..
        })
    ));
}

#[test]
fn a_tie_at_an_ap_boundary_does_not_interleave_decoded_pictures() {
    let mut rx = interleaving::Interleaved::new(limits(5, 64));
    // The AP spans 3..=4. Two equal-DON NALs of another picture
    // follow in transmission order but can both precede that AP.
    rx.receive(&ordered_packet(
        1,
        20,
        true,
        &[0, 0xe1, 0, 3, 0, 3, 0, 0xa1, 0x98, 0, 2, 0, 0xa9],
    ))
    .unwrap();
    rx.receive(&ordered_packet(2, 10, false, &[0, 0xa1, 0, 3, 0x98]))
        .unwrap();
    rx.receive(&ordered_packet(3, 10, true, &[0, 0xa9, 0, 3]))
        .unwrap();
    rx.finish();
    for expected in [10, 20] {
        let group = rx.pop().unwrap();
        assert_eq!(group.first.timestamp, expected);
        assert_eq!(group.units.unwrap(), [nal(AUD), nal(EOS)]);
    }
    assert!(rx.pop().is_none());
}

#[test]
fn interrupted_fu_before_the_first_complete_nal_anchors_don_wrap() {
    let mut rx = interleaving::Interleaved::new(limits(9, 64));
    // The incomplete IDR is the only source of the pre-wrap DON.
    rx.receive(&ordered_packet(
        42,
        100,
        false,
        &[0, 0xe9, 0x87, 0xff, 0xff, 0xc1],
    ))
    .unwrap();
    rx.receive(&ordered_packet(43, 200, true, &[0, 0xa1, 0, 0, 0x98]))
        .unwrap();
    rx.finish();
    let broken = rx.pop().unwrap();
    assert_eq!(broken.first.timestamp, 100);
    assert!(matches!(
        broken.units,
        Err(RtpError::IncompleteAccessUnit(
            ReassemblyError::UnfinishedFragment { sequence: 42, .. }
        ))
    ));
    assert_eq!(rx.pop().unwrap().units.unwrap(), [nal(AUD)]);
    assert!(rx.pop().is_none());
}

#[test]
fn a_fragment_cannot_grow_past_the_remaining_depacketization_budget() {
    // An early AUD accounts for 3 bytes. The restored IDR needs 5 more.
    let aud = ordered_packet(1, 20, true, &[0, 0xa1, 0, 1, 0x98]);
    let begin = ordered_packet(2, 10, false, &[0, 0xe9, 0x87, 0, 0, 0xc1]);
    let middle = ordered_packet(3, 10, false, &[0, 0xe9, 7, 0xa6]);
    let end = ordered_packet(4, 10, true, &[0, 0xe9, 0x67, 0x60]);
    for (bytes, limit_at) in [(5, 2), (6, 3), (7, 4), (8, 5)] {
        let mut rx = interleaving::Interleaved::new(limits(4, bytes));
        for packet in [&aud, &begin, &middle, &end] {
            let result = rx.receive(packet);
            if packet.header.sequence_number == limit_at {
                assert!(matches!(result, Err(RtpError::ReorderCapacity)));
                break;
            }
            result.unwrap();
        }
        rx.finish();
        if bytes == 8 {
            assert_eq!(rx.pop().unwrap().units.unwrap(), [nal(IDR)]);
            assert_eq!(rx.pop().unwrap().units.unwrap(), [nal(AUD)]);
        }
        assert!(rx.pop().is_none());
    }
}

#[test]
fn equal_dons_and_missing_markers_cannot_grow_the_window_without_bound() {
    let mut rx = interleaving::Interleaved::new(limits(1, 64 * 1024));
    for seq in 0..ReassemblyBudget::MAX_PACKETS as u16 {
        rx.receive(&ordered_packet(
            seq,
            u32::from(seq),
            false,
            &[0, 0xa1, 0, 0, 0x98],
        ))
        .unwrap();
        assert!(!rx.ready());
    }
    let seq = ReassemblyBudget::MAX_PACKETS as u16;
    let packet = ordered_packet(seq, u32::from(seq), true, &[0, 0xa1, 0, 0, 0x98]);
    assert!(matches!(
        rx.receive(&packet),
        Err(RtpError::ReorderCapacity)
    ));
    rx.visit_pending(&mut |_| panic!("over-capacity prefix was retained"));
    rx.receive(&ordered_packet(
        seq + 1,
        u32::from(seq),
        true,
        &[0, 0xa1, 0, 1, 0x98],
    ))
    .unwrap();
    rx.finish();
    assert_eq!(rx.pop().unwrap().units.unwrap(), [nal(AUD)]);
    assert!(rx.pop().is_none());
}

#[test]
fn don_half_cycle_depends_on_the_direction_of_the_raw_numbers() {
    let low = ordered_packet(1, 1, true, &[0, 0xa1, 0, 0, 0x98]);
    let high = ordered_packet(2, 2, true, &[0, 0xa1, 0x80, 0, 0x98]);
    let mut rx = interleaving::Interleaved::new(limits(32767, 6));
    rx.receive(&low).unwrap();
    assert!(matches!(
        rx.receive(&high),
        Err(RtpError::PayloadField {
            field: "vvc.don_diff",
            value: 32768,
            max: 32767,
            ..
        })
    ));
    let mut rx = interleaving::Interleaved::new(limits(32767, 6));
    rx.receive(&high).unwrap();
    rx.receive(&low).unwrap();
    assert_eq!(rx.pop().unwrap().first.timestamp, 2);
    rx.finish();
    assert_eq!(rx.pop().unwrap().first.timestamp, 1);
}

#[test]
fn ap_occupancy_is_derived_from_restored_nals_individually() {
    // DONL 65535, then 0 and 1. Occupancy peaks at 3+5 bytes, then 5+2.
    let ap = ordered_packet(
        1,
        10,
        true,
        &[
            0, 0xe1, 0xff, 0xff, 0, 3, 0, 0xa1, 0x98, 0, 5, 0, 0x39, 0xc1, 0xa6, 0x60, 0, 2, 0,
            0xa9,
        ],
    );
    let mut rx = interleaving::Interleaved::new(limits(1, 8));
    rx.receive(&ap).unwrap();
    assert!(!rx.ready());
    rx.finish();
    assert_eq!(
        rx.pop().unwrap().units.unwrap(),
        [nal(AUD), nal(IDR), nal(EOS)]
    );
    let mut rx = RtpVvcSequencer::new(None, Some(limits(1, 7)));
    assert!(matches!(rx.enqueue(ap), Err(RtpError::ReorderCapacity)));
    assert!(rx.try_dump().is_empty());
    assert!(rx.finish().is_empty());
    assert!(rx.take_rejections().is_empty());
}

fn vtm_pictures() -> Vec<codec_vvc::VvcAccessUnit<()>> {
    use codec_vvc::{VvcAccessUnitAssembler, VvcAnnexB};
    let sample = Bytes::from_static(include_bytes!(
        "../../../../../analyzer/inputs/tests/vtm.vvc"
    ));
    let stream = VvcAnnexB::decode_exact(sample).unwrap();
    let mut assembler = VvcAccessUnitAssembler::default();
    let mut pictures = Vec::new();
    for unit in stream.units() {
        pictures.extend(assembler.push(unit.nal.clone(), ()).unwrap());
    }
    pictures.extend(assembler.finish().unwrap());
    assert_eq!(pictures.len(), 3);
    pictures
}

#[test]
fn slice_first_vtm_restores_every_nal_across_fragment_and_ap_thresholds() {
    let pictures = vtm_pictures();
    let mode = VvcSendMode::slice_first(171).unwrap();
    // Cover every size from one start-FU byte through a complete prefix
    // AP, then a jumbo packet. Both DONL and sequence numbers wrap.
    for capacity in (6..=192).chain([1400]) {
        let mut h = header();
        h.sequence_number = u16::MAX - 2;
        let mtu = h.encoded_len() + capacity;
        let mut tx = VvcPacketizer::new(mode, u16::MAX - 4);
        let mut rx = RtpVvcSequencer::new(None, Some(limits(1, 171)));
        let mut decoded = Vec::new();
        for (index, picture) in pictures.iter().enumerate() {
            h.timestamp = 3_000 * index as u32;
            let packets = tx.packetize(&h, mtu, &picture.clone().into_nals()).unwrap();
            let count = packets.len();
            for (i, packet) in packets.into_iter().enumerate() {
                assert_eq!(packet.header.sequence_number, h.sequence_number);
                h.sequence_number = h.sequence_number.wrapping_add(1);
                assert_eq!(packet.header.marker, i + 1 == count);
                let wire = packet.encode_to_bytes().unwrap();
                assert!(wire.len() <= mtu);
                rx.enqueue(RtpTrivialPacket::decode_exact(wire).unwrap())
                    .unwrap();
                decoded.extend(rx.try_dump());
                assert!(
                    rx.take_rejections().is_empty(),
                    "payload capacity {capacity}"
                );
            }
            assert_eq!(decoded.len(), index);
        }
        decoded.extend(rx.finish());
        assert!(rx.take_rejections().is_empty());
        assert_eq!(decoded.len(), pictures.len());
        for (i, item) in decoded.into_iter().enumerate() {
            let RtpBufferItem::Video(RtpBufferVideoItem::Vvc(item)) = item else {
                panic!("unexpected VVC sequence output");
            };
            assert_eq!(item.rtp_header.timestamp, 3_000 * i as u32);
            assert_eq!(
                item.unit.as_ref(),
                &pictures[i],
                "payload capacity {capacity}"
            );
        }
    }
}

#[test]
fn every_interleaving_of_three_vtm_picture_prefixes_and_suffixes_restores_decode_order() {
    use itertools::Itertools;

    let pictures = vtm_pictures();
    let mut packets = Vec::new();
    let mut don = 0u16;
    for au in &pictures {
        let mut units = au.clone().into_nals();
        let suffix = units.pop().unwrap();
        let end = don + units.len() as u16;
        for (first, last, payload) in [
            (don, end - 1, VvcRtpPayload::Aggregation(units)),
            (end, end, VvcRtpPayload::Single(suffix)),
        ] {
            let raw = VvcRtpPacket {
                donl: Some(first.wrapping_sub(4)),
                payload,
            }
            .encode_to_bytes()
            .unwrap();
            packets.push((first, last, raw));
        }
        don = end + 1;
    }
    // Compute the true minimum sprop-max-don-diff independently from
    // the original unwrapped positions, then put the wrap inside the IDR.
    let mut cases = 0;
    for input in (0..packets.len()).permutations(packets.len()) {
        let mut high = 0u16;
        let mut diff = 0;
        for &i in &input {
            let (first, last, _) = packets[i];
            diff = diff.max(high.saturating_sub(first));
            high = high.max(last);
        }
        if diff == 0 {
            continue; // This single permutation uses the in-order format.
        }
        cases += 1;
        let mut rx = RtpVvcSequencer::new(None, Some(limits(diff, 1024)));
        rx.enable_packet_lineage();
        let mut sources = [Vec::new(), Vec::new(), Vec::new()];
        let mut decoded = Vec::new();
        for (index, &i) in input.iter().enumerate() {
            let seq = (index as u16).wrapping_sub(3);
            let au = i / 2;
            sources[au].push(seq);
            let marker = sources[au].len() == 2;
            let packet = ordered_packet(seq, au as u32 * 3000, marker, &packets[i].2);
            rx.enqueue(packet).unwrap();
            decoded.extend(rx.try_dump());
            assert!(rx.take_rejections().is_empty(), "{input:?}");
        }
        decoded.extend(rx.finish());
        assert!(rx.take_rejections().is_empty(), "{input:?}");
        assert_eq!(decoded.len(), pictures.len(), "{input:?}");
        for (i, item) in decoded.into_iter().enumerate() {
            let RtpBufferItem::Video(RtpBufferVideoItem::Vvc(item)) = item else {
                panic!()
            };
            assert_eq!(item.rtp_header.timestamp, i as u32 * 3000, "{input:?}");
            assert_eq!(
                item.packet_sequences.as_deref(),
                Some(sources[i].as_slice())
            );
            assert_eq!(item.unit.as_ref(), &pictures[i], "{input:?}");
        }
    }
    assert_eq!(cases, 719);
}

#[test]
fn in_order_lineage_is_bounded_by_the_completed_au_across_wrap_and_loss() {
    let picture = vtm_pictures().remove(0);
    let mut h = header();
    h.sequence_number = u16::MAX - 2;
    let packets = VvcPacketizer::default()
        .packetize(&h, 48, &picture.clone().into_nals())
        .unwrap();
    let sequences: Vec<_> = packets.iter().map(|p| p.header.sequence_number).collect();
    assert!(sequences.contains(&0));
    assert!(packets.iter().any(|p| matches!(
        VvcRtpPacket::decode_with_exact(p.payload.clone(), IN_ORDER).unwrap().payload,
        VvcRtpPayload::Fragment(_)
    )));
    for capture in [false, true] {
        let mut rx = RtpVvcSequencer::new_passthru(None);
        if capture {
            rx.enable_packet_lineage();
        }
        // Lose a packet in a partial AU. Neither its prefix nor the
        // rejected suffix may leak into the subsequent IDR.
        rx.enqueue(ordered_packet(50, 100, false, AUD)).unwrap();
        let mut pending = Vec::new();
        rx.visit_pending_packet_timestamps(&mut |ts| pending.push(ts));
        assert_eq!(pending, [100]);
        assert!(rx.enqueue(ordered_packet(52, 100, true, IDR)).is_err());
        rx.visit_pending_packet_timestamps(&mut |_| panic!("rejected AU retained"));
        assert!(rx.try_dump().is_empty());
        for packet in &packets {
            rx.enqueue(packet.clone()).unwrap();
        }
        let item = dump_picture(&mut rx);
        assert_eq!(item.unit.as_ref(), &picture);
        assert_eq!(
            item.packet_sequences.as_deref(),
            capture.then_some(sequences.as_slice())
        );
        rx.visit_pending_packet_timestamps(&mut |_| panic!("completed AU retained"));
        assert!(rx.finish().is_empty());
    }
}

#[test]
fn runtime_vtm_sdp_and_inband_roundtrip_keep_order_config_and_clock() {
    let pictures = vtm_pictures();
    let config = pictures[0].config();
    let params = RtpVvcFmtp::try_from(config).unwrap();
    let text = params.to_string();
    let inspected = RtpVvcFmtp::inspect_text(&text);
    assert_eq!(inspected.parsed.unwrap(), params);
    let sdp = params.to_video_config().unwrap().unwrap();
    assert_eq!(sdp.sps(), config.sps());
    assert_eq!(sdp.pps(), config.pps());
    assert!(sdp.aps().is_empty());
    assert!(!config.aps().is_empty());

    let mtu = 96;
    let mut tx = RtpVvcPacketizer::new(mtu, 42, 96.try_into().unwrap());
    let mut rx = RtpVvcSequencer::new_passthru(Some(sdp));
    let mut inband = RtpVvcSequencer::new_passthru(None);
    let h = header();
    tx.set_rtp_header(h.clone());
    assert_eq!(tx.get_rtp_clockrate(), 90_000);
    tx.set_frame_timestamp_ns(0);
    tx.packetize(vvc_item(RtpTrivialPacketizerVvcItem::Config(Box::new(
        config.clone(),
    ))))
    .unwrap();
    assert_eq!(tx.rtp_header().sequence_number, h.sequence_number);
    assert!(tx.build().unwrap().is_empty());

    let mut next = h.sequence_number;
    let mut saw_fu = false;
    let mut saw_ap = false;
    for (index, picture) in pictures.iter().enumerate() {
        tx.set_frame_timestamp_ns(1_000_000_000 + index as u64 * 33_333_333);
        tx.packetize(vvc_item(RtpTrivialPacketizerVvcItem::AccessUnit(Box::new(
            picture.clone(),
        ))))
        .unwrap();
        let packets = tx.build().unwrap();
        let first = next;
        for (i, packet) in packets.iter().enumerate() {
            assert_eq!(packet.header.sequence_number, next);
            next = next.wrapping_add(1);
            assert_eq!(packet.header.timestamp, h.timestamp + index as u32 * 3_000);
            assert_eq!(packet.header.marker, i + 1 == packets.len());
            let raw = packet.encode_to_bytes().unwrap();
            assert!(raw.len() <= mtu);
            let parsed = RtpTrivialPacket::decode_exact(raw).unwrap();
            match VvcRtpPacket::decode_with_exact(parsed.payload.clone(), IN_ORDER)
                .unwrap()
                .payload
            {
                VvcRtpPayload::Fragment(_) => saw_fu = true,
                VvcRtpPayload::Aggregation(_) => saw_ap = true,
                _ => (),
            }
            rx.enqueue(parsed.clone()).unwrap();
            inband.enqueue(parsed).unwrap();
        }
        assert_eq!(tx.rtp_header().sequence_number, next);
        for receiver in [&mut rx, &mut inband] {
            let items = receiver.try_dump();
            assert_eq!(items.len(), 1);
            let item = &items[0];
            assert_eq!(item.get_sequence_number(), first);
            assert_eq!(item.packet_timestamp(), h.timestamp + index as u32 * 3_000);
            let RtpBufferItem::Video(RtpBufferVideoItem::Vvc(vvc)) = item else {
                panic!()
            };
            assert_eq!(vvc.unit.as_ref(), picture);
            assert_eq!(vvc.unit.is_random_access(), index == 0);
            let (sig, cfg) = vvc.inband_config().unwrap();
            assert!(!sig.is_empty());
            assert!(
                cfg.same_decoder_config(&codec_common::video::VideoConfig::from(
                    picture.config().clone()
                ))
            );
        }
    }
    assert!(saw_fu && saw_ap);
}

#[test]
fn late_join_replays_missing_sets_in_dependency_order_on_each_idr() {
    let key = vtm_pictures().remove(0);
    let mut tx = RtpVvcPacketizer::new(96, 42, 96.try_into().unwrap());
    for keep_sps in [false, true] {
        let mut units = key.clone().into_nals();
        units.retain(|nal| {
            let kind = nal.header().nal_unit_type;
            !kind.is_parameter_set() || (keep_sps && kind == VvcNaluType::SpsNut)
        });
        let idr = codec_vvc::VvcAccessUnit::try_new(Some(key.config().clone()), units).unwrap();
        tx.packetize(vvc_item(RtpTrivialPacketizerVvcItem::AccessUnit(Box::new(
            idr,
        ))))
        .unwrap();
        // A new reader must receive the complete configuration on either refresh.
        let mut rx = RtpVvcSequencer::new_passthru(None);
        for packet in tx.build().unwrap() {
            rx.enqueue(packet).unwrap();
        }
        let mut frames = rx.try_dump();
        assert_eq!(frames.len(), 1);
        let RtpBufferItem::Video(RtpBufferVideoItem::Vvc(item)) = frames.remove(0) else {
            panic!()
        };
        assert_eq!(item.unit.config(), key.config());
        let units = item.unit.into_nals();
        assert_eq!(units[0].header().nal_unit_type, VvcNaluType::AudNut);
        assert_eq!(&units[1], key.config().sps());
        assert_eq!(&units[2], key.config().pps());
        assert_eq!(units.len(), key.units().len());
    }
}

fn vtm_with_suffix_aps(change_sign: bool) -> [codec_vvc::VvcAccessUnit; 2] {
    let mut pictures = vtm_pictures();
    let mut first = pictures.remove(0).into_nals();
    let second = pictures.remove(0).into_nals();
    let mut payload = first[3].payload().to_vec();
    if change_sign {
        *payload.last_mut().unwrap() ^= 4; // lmcs_delta_sign_crs_flag
    }
    let suffix = VvcNalUnit::try_new(
        VvcNaluHeader::new(VvcNaluType::SuffixApsNut),
        payload.into(),
    )
    .unwrap();
    first.push(suffix.clone());
    let mut assembler = codec_vvc::VvcAccessUnitAssembler::default();
    let pair = [first, second].map(|nals| {
        for nal in nals {
            assert!(assembler.push(nal, ()).unwrap().is_none());
        }
        assembler.finish().unwrap().unwrap()
    });
    assert!(!pair[0].config().aps().contains(&suffix));
    assert!(pair[1].config().aps().contains(&suffix));
    pair
}

fn dump_picture(rx: &mut RtpVvcSequencer) -> RtpVvcBufferItem {
    let mut frames = rx.try_dump();
    assert_eq!(frames.len(), 1);
    let RtpBufferItem::Video(RtpBufferVideoItem::Vvc(item)) = frames.remove(0) else {
        panic!()
    };
    item
}

#[test]
fn sender_only_reuses_suffix_aps_after_committing_the_preceding_picture() {
    let [first, second] = vtm_with_suffix_aps(false);
    let frame = |au: &codec_vvc::VvcAccessUnit| {
        vvc_item(RtpTrivialPacketizerVvcItem::AccessUnit(Box::new(
            au.clone(),
        )))
    };
    let mut tx = RtpVvcPacketizer::new(96, 42, 96.try_into().unwrap());
    let initial = tx.rtp_header().clone();
    let oversized = RtpHeaderBuilder::new(initial.payload_type().try_into().unwrap())
        .ssrc(initial.ssrc)
        .sequence_number(initial.sequence_number)
        .extension(RtpHeaderExtension::try_new(0x4321, Bytes::from_static(&[0; 96])).unwrap())
        .build();
    tx.set_rtp_header(oversized);
    assert!(matches!(
        tx.packetize(frame(&first)),
        Err(RtpError::MTUTooSmall(_))
    ));
    tx.set_rtp_header(initial.clone());
    assert!(matches!(
        tx.packetize(frame(&second)),
        Err(RtpError::VvcConfiguration(_))
    ));
    assert_eq!(tx.rtp_header().sequence_number, initial.sequence_number);
    assert!(tx.build().unwrap().is_empty());
    let mut rx = RtpVvcSequencer::new_passthru(None);
    for (i, au) in [&first, &second].into_iter().enumerate() {
        tx.set_frame_timestamp_ns(i as u64 * 33_333_333);
        tx.packetize(vvc_item(RtpTrivialPacketizerVvcItem::Config(Box::new(
            au.config().clone(),
        ))))
        .unwrap();
        tx.packetize(frame(au)).unwrap();
        for packet in tx.build().unwrap() {
            rx.enqueue(packet).unwrap();
        }
        assert_eq!(dump_picture(&mut rx).unit.as_ref(), au);
    }
    let mut other = tx.rtp_header().clone();
    other.ssrc += 1;
    tx.set_rtp_header(other);
    assert!(matches!(
        tx.packetize(frame(&second)),
        Err(RtpError::VvcConfiguration(_))
    ));
    assert!(tx.build().unwrap().is_empty());
}

#[test]
fn refresh_skips_unused_suffix_history_without_claiming_it_was_sent() {
    use codec_vvc::{
        VvcAccessUnit,
        access::{VvcSliceContext, VvcSliceHeader},
    };

    let key = vtm_pictures().remove(0);
    let mut first = key.clone().into_nals();
    let mut lmcs = first[3].payload().to_vec();
    assert_eq!(lmcs[0], 0x20);
    lmcs[0] = 0x21; // LMCS APS id 1. VTM's original PH uses id 0.
    let suffix =
        VvcNalUnit::try_new(VvcNaluHeader::new(VvcNaluType::SuffixApsNut), lmcs.into()).unwrap();
    first.push(suffix.clone());
    let first = VvcAccessUnit::try_new(None, first).unwrap();
    let inherited = first.config_after_picture().unwrap();
    let refresh = VvcAccessUnit::try_new(Some(inherited.clone()), key.clone().into_nals()).unwrap();
    assert!(refresh.config().aps().contains(&suffix));
    assert!(!refresh.references_aps(&suffix));

    // Change the actual two-bit PH reference, not the inherited slot table.
    let mut dependent = key.into_nals();
    let slice = &mut dependent[5];
    let report = VvcSliceHeader::inspect_bytes_with(
        slice.payload().clone(),
        VvcSliceContext {
            config: &inherited,
            kind: slice.header().nal_unit_type,
            temporal_id: slice.header().temporal_id(),
            picture_header: None,
        },
    );
    report.parsed.unwrap();
    let id = report
        .tree
        .find_by_path("ebsp.rbsp.picture_header_rbsp.ph_lmcs_aps_id")
        .unwrap();
    assert_eq!(id.value, SyntaxValue::UInt(0));
    let low_bit = id.span.end.to_wire_bits() as usize - 1;
    let mut bytes = slice.payload().to_vec();
    bytes[low_bit / 8] |= 0x80 >> (low_bit % 8);
    *slice = VvcNalUnit::try_new(slice.header(), bytes.into()).unwrap();
    let dependent = VvcAccessUnit::try_new(Some(inherited), dependent).unwrap();
    assert_eq!(dependent.picture_header().ph_lmcs_aps_id, Some(1));
    assert!(dependent.references_aps(&suffix));

    let item = |au: &VvcAccessUnit| {
        vvc_item(RtpTrivialPacketizerVvcItem::AccessUnit(Box::new(
            au.clone(),
        )))
    };
    for joined_late in [false, true] {
        let mut tx = RtpVvcPacketizer::new(96, 42, 96.try_into().unwrap());
        let mut rx = RtpVvcSequencer::new_passthru(None);
        let pictures = [if joined_late { &refresh } else { &first }, &refresh];
        for (i, picture) in pictures.into_iter().enumerate() {
            tx.set_frame_timestamp_ns(i as u64 * 33_333_333);
            tx.packetize(item(picture)).unwrap();
            for packet in tx.build().unwrap() {
                rx.enqueue(packet).unwrap();
            }
            let received = dump_picture(&mut rx);
            assert_eq!(received.unit.units(), picture.units());
            assert!(received.unit.is_random_access());
        }
        tx.set_frame_timestamp_ns(66_666_666);
        let seq = tx.rtp_header().sequence_number;
        let result = tx.packetize(item(&dependent));
        if joined_late {
            assert!(matches!(result, Err(RtpError::VvcConfiguration(_))));
            assert_eq!(tx.rtp_header().sequence_number, seq);
            assert!(tx.build().unwrap().is_empty());
        } else {
            result.unwrap();
            for packet in tx.build().unwrap() {
                rx.enqueue(packet).unwrap();
            }
            assert_eq!(dump_picture(&mut rx).unit.as_ref(), &dependent);
        }
    }
}

#[test]
fn cancelled_built_sample_does_not_establish_a_new_suffix_aps() {
    let [update, dependent] = vtm_with_suffix_aps(true);
    let frame = |au| vvc_item(RtpTrivialPacketizerVvcItem::AccessUnit(Box::new(au)));
    let mut tx = RtpVvcPacketizer::new(96, 42, 96.try_into().unwrap());
    tx.packetize(frame(vtm_pictures().remove(0))).unwrap();
    assert!(!tx.build().unwrap().is_empty());
    tx.packetize(frame(update.clone())).unwrap();
    assert!(tx.build().unwrap().len() > 1);
    tx.discard_built(1);
    let seq = tx.rtp_header().sequence_number;
    assert!(matches!(
        tx.packetize(frame(dependent.clone())),
        Err(RtpError::VvcConfiguration(_))
    ));
    assert_eq!(tx.rtp_header().sequence_number, seq);
    assert!(tx.build().unwrap().is_empty());
    tx.packetize(frame(update)).unwrap();
    assert!(!tx.build().unwrap().is_empty());
    tx.packetize(frame(dependent)).unwrap();
    assert!(!tx.build().unwrap().is_empty());
}

#[test]
fn padding_preserves_vvc_reassembly_and_prefix_continuity_across_wrap() {
    let mut tx = VvcPacketizer::default();
    let mut rx = RtpVvcSequencer::new_passthru(None);
    let mut h = header();
    for picture in vtm_pictures().into_iter().take(2) {
        let packets = tx.packetize(&h, 96, &picture.clone().into_nals()).unwrap();
        for mut packet in packets {
            packet.header.sequence_number = h.sequence_number;
            rx.enqueue(packet).unwrap();
            h.sequence_number = h.sequence_number.wrapping_add(1);
            // Neither another SSRC nor a future sequence fills this slot.
            rx.account_non_media(h.ssrc + 1, h.sequence_number);
            rx.account_non_media(h.ssrc, h.sequence_number.wrapping_add(1));
            rx.account_non_media(h.ssrc, h.sequence_number);
            h.sequence_number = h.sequence_number.wrapping_add(1);
        }
        assert_eq!(dump_picture(&mut rx).unit.as_ref(), &picture);
        h.timestamp += 3000;
    }
}

#[test]
fn lost_prefix_across_a_marker_requires_a_self_contained_refresh() {
    let mut pictures = vtm_pictures();
    let first = pictures.remove(0);
    let mut second = pictures.remove(0).into_nals();
    assert_eq!(second.remove(0).header().nal_unit_type, VvcNaluType::AudNut);
    let mut tx = VvcPacketizer::default();
    let mut rx = RtpVvcSequencer::new_passthru(None);
    let mut h = header();
    h.sequence_number = 1;
    h.timestamp = 3000;
    let mut packets = tx.packetize(&h, 1200, &first.clone().into_nals()).unwrap();
    assert_eq!(packets.len(), 1);
    rx.enqueue(packets.pop().unwrap()).unwrap();
    assert_eq!(dump_picture(&mut rx).unit.as_ref(), &first);
    rx.account_non_media(h.ssrc + 1, 2);
    rx.account_non_media(h.ssrc, 3);
    // Packet 2 could have contained an AUD and a replacement prefix APS.
    // Packet 3 is itself a syntactically complete TRAIL + suffix SEI AP.
    for seq in [3, 4] {
        h.sequence_number = seq;
        h.timestamp += 3000;
        let mut packets = tx.packetize(&h, 1200, &second).unwrap();
        assert_eq!(packets.len(), 1);
        assert!(matches!(
            rx.enqueue(packets.pop().unwrap()),
            Err(RtpError::IncompleteAccessUnit(
                ReassemblyError::SequenceGap {
                    expected: 2,
                    received: 3
                }
            ))
        ));
        assert!(rx.try_dump().is_empty());
    }
    h.sequence_number = 5;
    h.timestamp += 3000;
    let mut bare = first.clone().into_nals();
    bare.retain(|n| !n.header().nal_unit_type.is_parameter_set());
    let mut packets = tx.packetize(&h, 1200, &bare).unwrap();
    assert_eq!(packets.len(), 1);
    assert!(rx.enqueue(packets.pop().unwrap()).is_err());
    assert!(rx.try_dump().is_empty());
    h.sequence_number = 6;
    h.timestamp += 3000;
    for packet in tx.packetize(&h, 96, &first.clone().into_nals()).unwrap() {
        rx.enqueue(packet).unwrap();
    }
    assert_eq!(dump_picture(&mut rx).unit.as_ref(), &first);
}

#[test]
fn gap_recovery_accepts_sdp_sets_but_requires_fresh_inband_aps() {
    let first = vtm_pictures().remove(0);
    let baseline = RtpVvcFmtp::try_from(first.config())
        .unwrap()
        .to_declarative_video_config()
        .unwrap()
        .unwrap();
    assert!(baseline.aps().is_empty());
    let mut units = first.clone().into_nals();
    units.retain(|n| {
        !matches!(
            n.header().nal_unit_type,
            VvcNaluType::VpsNut | VvcNaluType::SpsNut | VvcNaluType::PpsNut
        )
    });
    let mut bare = units.clone();
    bare.retain(|n| !n.header().nal_unit_type.is_parameter_set());
    let packet = |seq: u16, nals: &[VvcNalUnit]| {
        let mut h = header();
        h.sequence_number = seq;
        h.timestamp = u32::from(seq) * 3000;
        let mut packets = VvcPacketizer::default().packetize(&h, 1200, nals).unwrap();
        assert_eq!(packets.len(), 1);
        packets.pop().unwrap()
    };
    for skip_aps in [false, true] {
        let mut rx = RtpVvcSequencer::new_passthru(Some(baseline.clone()));
        rx.enqueue(packet(1, &units)).unwrap();
        assert_eq!(dump_picture(&mut rx).unit.config(), first.config());
        if skip_aps {
            assert!(rx.enqueue(packet(3, &bare)).is_err());
            assert!(rx.try_dump().is_empty());
        }
        rx.enqueue(packet(if skip_aps { 4 } else { 3 }, &units))
            .unwrap();
        assert_eq!(dump_picture(&mut rx).unit.config(), first.config());
    }

    // Do not resurrect a stale SDP SPS after an in-band replacement.
    let mut updated = first.into_nals();
    let sps = updated
        .iter_mut()
        .find(|n| n.header().nal_unit_type == VvcNaluType::SpsNut)
        .unwrap();
    let mut ebsp = sps.payload().to_vec();
    ebsp[3] = 48; // Level 3.0, below the negotiated ceiling.
    *sps = VvcNalUnit::try_new(sps.header(), ebsp.into()).unwrap();
    let mut rx = RtpVvcSequencer::new_passthru(Some(baseline));
    rx.enqueue(packet(1, &updated)).unwrap();
    dump_picture(&mut rx);
    assert!(rx.enqueue(packet(3, &units)).is_err());
    assert!(rx.try_dump().is_empty());
    rx.enqueue(packet(4, &updated)).unwrap();
    assert!(dump_picture(&mut rx).unit.is_random_access());
}

#[test]
fn suffix_aps_requires_continuity_and_cannot_override_eos() {
    let [first, second] = vtm_with_suffix_aps(false);
    for (eos, missing) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut tx = VvcPacketizer::default();
        let mut rx = RtpVvcSequencer::new_passthru(None);
        let mut h = header();
        let mut units = first.clone().into_nals();
        if eos {
            units.push(nal(EOS));
        }
        let mut send = |rx: &mut RtpVvcSequencer, nals: &[VvcNalUnit]| {
            h.timestamp += 1500;
            for packet in tx.packetize(&h, 1200, nals).unwrap() {
                h.sequence_number = packet.header.sequence_number.wrapping_add(1);
                rx.enqueue(packet)?;
            }
            Ok::<_, RtpError>(())
        };
        send(&mut rx, &units).unwrap();
        let before = dump_picture(&mut rx);
        assert_eq!(before.unit.config(), first.config());
        if missing {
            // M on an AUD alone can be all that remains of a lost picture.
            assert!(send(&mut rx, &[nal(AUD)]).is_err());
            assert!(rx.try_dump().is_empty());
        }
        if missing || eos {
            let error = send(&mut rx, &second.clone().into_nals()).unwrap_err();
            if missing {
                assert!(matches!(
                    error,
                    RtpError::IncompleteAccessUnit(ReassemblyError::RejectedPrefix { sequence: 0 })
                ));
            }
            assert!(rx.try_dump().is_empty());
            send(&mut rx, &first.clone().into_nals()).unwrap();
            assert!(dump_picture(&mut rx).unit.can_start_stream());
        }
        send(&mut rx, &second.clone().into_nals()).unwrap();
        let after = dump_picture(&mut rx);
        assert_eq!(after.unit.as_ref(), &second);
        assert_ne!(
            before.inband_config().unwrap().0,
            after.inband_config().unwrap().0
        );
    }
}

#[test]
fn in_order_drain_retains_each_interrupted_au_across_sequence_wrap() {
    let mut rx = RtpVvcSequencer::new_passthru(None);
    let mut h = header();
    for (i, payload) in [AUD, IDR, AUD, AUD].into_iter().enumerate() {
        h.sequence_number = u16::MAX.wrapping_sub(1).wrapping_add(i as u16);
        h.timestamp = 9000 + (i as u32).saturating_sub(1) * 3000;
        h.marker = false;
        rx.enqueue(RtpTrivialPacket::new(
            h.clone(),
            Bytes::from_static(payload),
        ))
        .unwrap();
    }
    assert!(rx.try_dump().is_empty());
    let rejected = rx.take_rejections();
    assert_eq!(rejected.len(), 2);
    for ((first, error), (start, end)) in
        rejected.into_iter().zip([(u16::MAX - 1, u16::MAX), (0, 0)])
    {
        assert_eq!(first.sequence_number, start);
        assert!(matches!(error, RtpError::IncompleteAccessUnit(
            ReassemblyError::MissingMarker { sequence, .. }
        ) if sequence == end));
    }
    assert!(rx.finish().is_empty());
    let tail = rx.take_rejections();
    assert_eq!(tail.len(), 1);
    assert_eq!(tail[0].0.sequence_number, 1);
    assert!(rx.finish().is_empty());
    assert!(rx.take_rejections().is_empty());
}

#[test]
fn runtime_rejects_ambiguous_au_and_recovers_without_a_partial_configuration() {
    let mut pictures = vtm_pictures();
    let picture = pictures.remove(0);
    let h = header();
    let mut tx = RtpVvcPacketizer::new(h.encoded_len() + 3, 42, 96.try_into().unwrap());
    tx.set_rtp_header(h.clone());
    let frame = RtpPacketizerItem::Video(RtpPacketizerVideoItem::Vvc(
        RtpTrivialPacketizerVvcItem::AccessUnit(Box::new(picture.clone())),
    ));
    assert!(matches!(tx.packetize(frame), Err(RtpError::MTUTooSmall(_))));
    assert_eq!(tx.rtp_header().sequence_number, h.sequence_number);
    assert!(tx.build().unwrap().is_empty());

    let mut tx = VvcPacketizer::default();
    let mut rx = RtpVvcSequencer::new_passthru(None);
    let units = picture.into_nals();
    let mut mixed = units.clone();
    mixed.extend(pictures.remove(0).into_nals());
    let packets = tx.packetize(&h, 1200, &mixed).unwrap();
    let (last, rest) = packets.split_last().unwrap();
    for packet in rest {
        rx.enqueue(packet.clone()).unwrap();
    }
    assert!(rx.enqueue(last.clone()).is_err());
    assert!(rx.try_dump().is_empty());
    let bare: Vec<_> = units
        .iter()
        .filter(|n| !n.header().nal_unit_type.is_parameter_set())
        .cloned()
        .collect();
    let packets = tx.packetize(&h, 1200, &bare).unwrap();
    assert!(
        packets
            .into_iter()
            .any(|packet| rx.enqueue(packet).is_err())
    );
    assert!(rx.try_dump().is_empty());
    for packet in tx.packetize(&h, 1200, &units).unwrap() {
        rx.enqueue(packet).unwrap();
    }
    assert_eq!(rx.try_dump().len(), 1);
}

#[test]
fn selected_fmtp_uses_the_inferred_sublayer_level_and_preserves_packet_order() {
    use codec_vvc::{VvcAnnexB, VvcConfig};

    let stream =
        VvcAnnexB::decode_exact(&include_bytes!("../../../../../codec/vvc/tests/vvenc-b.vvc")[..])
            .unwrap();
    let sps = &stream.units()[0].nal;
    // Six sublayers. Independently insert level 1 at index 4; entries
    // 0..3 inherit 1. The top sublayer retains level 2.1.
    assert_eq!(&sps.payload()[..7], &[0, 0xab, 2, 16, 0x80, 0, 0]);
    let with_level = |sublayer| {
        let mut payload = vec![0, 0xab, 2, 35, 0x80, 0x80, sublayer, 0];
        payload.extend_from_slice(&sps.payload()[7..]);
        VvcConfig::try_new(
            None,
            VvcNalUnit::try_new(sps.header(), payload.into()).unwrap(),
            stream.units()[1].nal.clone(),
        )
        .unwrap()
    };
    let config = with_level(16);
    let raised = with_level(32);
    for order in [
        VvcSendMode::IN_ORDER,
        VvcSendMode::slice_first(1024).unwrap(),
    ] {
        for tid in 0..=6 {
            let mode = order.with_sublayer_id(tid).unwrap();
            let declared = RtpVvcFmtp::from_config(&config, mode).unwrap();
            let text = declared.to_string();
            let report = RtpVvcFmtp::inspect_text(&text);
            let field = report.tree.find_by_path("sprop-sublayer-id").unwrap();
            assert_eq!(&text[field.span.byte_range()], tid.to_string());
            let mut parsed = report.parsed.unwrap();
            assert_eq!(parsed, text.parse().unwrap());
            assert_eq!(parsed.level_id, Some(if tid < 5 { 16 } else { 35 }));
            let binding = parsed.declarative_binding().unwrap();
            assert_eq!(binding.config(), Some(&config));
            assert_eq!(binding.send_mode().unwrap(), mode);
            assert_eq!(binding.sublayer_id(), Some(tid));
            assert_eq!(binding.ols_id(), None);
            // Only the sublayer level changes in the in-band replacement.
            // The selected tier/level must be checked on updates too.
            assert_eq!(binding.check_config(&raised).is_ok(), tid >= 5);
            parsed.level_id = Some(if tid < 5 { 35 } else { 16 });
            assert!(parsed.declarative_binding().is_err());
        }
    }
    let mut manual = RtpVvcFmtp::default();
    for tid in 0..=6 {
        manual.sprop_sublayer_id = Some(tid);
        let binding = manual.negotiated_binding().unwrap();
        assert_eq!(binding.sublayer_id(), Some(tid));
        assert!(binding.config().is_none());
    }
    manual.sprop_sublayer_id = Some(7);
    assert!(manual.declarative_binding().is_err());
    assert!(VvcSendMode::IN_ORDER.with_sublayer_id(7).is_err());
    assert!(VvcSendMode::IN_ORDER.with_ols_id(257).is_err());
    for id in [0, 1, 256] {
        let mode = VvcSendMode::IN_ORDER.with_ols_id(id).unwrap();
        assert!(RtpVvcFmtp::from_config(&config, mode).is_err());
        assert!(
            format!("sprop-ols-id={id}")
                .parse::<RtpVvcFmtp>()
                .unwrap()
                .declarative_binding()
                .is_err()
        );
    }
}

#[test]
fn runtime_fmtp_rejects_unsupported_modes_and_conflicting_sets() {
    let pictures = vtm_pictures();
    let config = pictures[0].config();
    let mut params = RtpVvcFmtp::try_from(config).unwrap();
    for extra in ["sprop-ols-id=1", "recv-ols-id=2", "recv-sublayer-id=1"] {
        let text = format!("{params};{extra}");
        assert!(
            text.parse::<RtpVvcFmtp>()
                .unwrap()
                .to_video_config()
                .is_err()
        );
    }
    params.sprop_pps.push(config.pps().clone());
    assert!(params.to_video_config().is_err());
    params.sprop_pps.pop();
    params.level_id = Some(params.effective_level_id() ^ 1);
    assert!(params.to_video_config().is_err());
    assert_eq!(RtpVvcFmtp::default().to_video_config().unwrap(), None);
}

#[test]
fn transport_rejects_multilayer_while_wire_inspection_preserves_it() {
    let layers = vec![nal(IDR), nal(&[1, 0x39, 0xc1, 0xa6, 0x60])];
    let h = header();
    assert!(matches!(
        VvcPacketizer::default().packetize(&h, 1200, &layers),
        Err(RtpError::VvcConfiguration(_))
    ));
    let packet = VvcRtpPacket {
        donl: None,
        payload: VvcRtpPayload::Aggregation(layers),
    };
    let bytes = packet.encode_to_bytes().unwrap();
    assert_eq!(
        VvcRtpPacket::inspect_bytes_with(bytes.clone(), IN_ORDER)
            .parsed
            .unwrap(),
        packet
    );
    let mut rx = VvcDepacketizer::default();
    assert!(matches!(
        rx.push(&RtpTrivialPacket::new(h, bytes)),
        Err(RtpError::VvcConfiguration(_))
    ));
}

#[test]
fn no_out_of_band_sets_can_only_negotiate_the_default_operating_point() {
    for text in [
        "profile-id=2",
        "tier-flag=1",
        "level-id=67",
        "sub-profile-id=AQIDBA",
        "interop-constraints=wA==",
        "interop-constraints=AA==",
        "max-recv-level-id=67",
        "max-lsr=4294967296",
        "max-fps=3000",
    ] {
        let params = text.parse::<RtpVvcFmtp>().unwrap();
        assert!(
            matches!(params.to_video_config(), Err(RtpError::VvcConfiguration(_))),
            "{text}"
        );
    }
    let text = "profile-id=1;tier-flag=0;level-id=51;interop-constraints=gA==;sprop-max-don-diff=0;sprop-sublayer-id=6";
    assert!(
        text.parse::<RtpVvcFmtp>()
            .unwrap()
            .to_video_config()
            .unwrap()
            .is_none()
    );
}

#[test]
fn inband_sps_cannot_widen_the_negotiated_operating_point() {
    let key = vtm_pictures().remove(0);
    let mut nals = key.clone().into_nals();
    let sps = nals
        .iter_mut()
        .find(|nal| nal.header().nal_unit_type == VvcNaluType::SpsNut)
        .unwrap();
    // VTM sample has two bytes of SPS prefix, one profile/tier byte,
    // then general_level_idc. Raise Level 3.1 to 4.1.
    let mut bytes = sps.payload().to_vec();
    assert_eq!(bytes[3], 51);
    bytes[3] = 67;
    *sps = VvcNalUnit::try_new(sps.header(), bytes.into()).unwrap();
    let raised = codec_vvc::VvcAccessUnit::try_new(None, nals.clone()).unwrap();
    let mut tx = VvcPacketizer::default();
    let mut packets = tx.packetize(&header(), 1200, &nals).unwrap();
    assert_eq!(packets.len(), 1);
    let altered = packets.pop().unwrap();
    let stage = || {
        vvc_item(RtpTrivialPacketizerVvcItem::Config(Box::new(
            raised.config().clone(),
        )))
    };
    let frame = || {
        vvc_item(RtpTrivialPacketizerVvcItem::AccessUnit(Box::new(
            raised.clone(),
        )))
    };
    for config in [None, Some(key.config().clone())] {
        let declared = config
            .as_ref()
            .map(RtpVvcFmtp::try_from)
            .transpose()
            .unwrap()
            .unwrap_or_default();
        let mut sender = RtpVvcPacketizer::new(1200, 42, 96.try_into().unwrap())
            .with_binding(declared.declarative_binding().unwrap())
            .unwrap();
        let seq = sender.rtp_header().sequence_number;
        assert!(matches!(
            sender.packetize(stage()),
            Err(RtpError::VvcConfiguration(_))
        ));
        assert!(matches!(
            sender.packetize(frame()),
            Err(RtpError::VvcConfiguration(_))
        ));
        assert_eq!(sender.rtp_header().sequence_number, seq);
        assert!(sender.build().unwrap().is_empty());
        let mut rx = RtpVvcSequencer::new_passthru(config);
        assert!(matches!(
            rx.enqueue(altered.clone()),
            Err(RtpError::VvcConfiguration(_))
        ));
        assert!(rx.try_dump().is_empty());
        for packet in tx
            .packetize(&header(), 1200, &key.clone().into_nals())
            .unwrap()
        {
            rx.enqueue(packet).unwrap();
        }
        assert_eq!(rx.try_dump().len(), 1);
    }
    let bound = RtpVvcFmtp::try_from(raised.config())
        .unwrap()
        .declarative_binding()
        .unwrap();
    let mut sender = RtpVvcPacketizer::new(1200, 42, 96.try_into().unwrap())
        .with_binding(bound.clone())
        .unwrap();
    sender.packetize(stage()).unwrap();
    sender.packetize(frame()).unwrap();
    assert!(!sender.build().unwrap().is_empty());
    let mut rx = RtpVvcSequencer::from_binding(bound).unwrap();
    rx.enqueue(altered).unwrap();
    assert_eq!(rx.try_dump().len(), 1);
}
