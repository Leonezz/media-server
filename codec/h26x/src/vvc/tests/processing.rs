//! H.274 V4 §§8.30.1–2. Original VTM 24.0 fields and independently
//! corrected field widths for two stages, unwrapped ATC and wrapped CLLI.
use super::*;
use crate::{VvcProcessingSuitability, VvcProcessingType};
use wire_codec::{BitWrite, MsbBitWriter};

const VTM24: &[u8] = &[7, 128, 3, 0, 147, 0, 64, 72, 0, 80];
const SPO: &[u8] = &[7, 128, 3, 1, 38, 0, 129, 32, 1, 64];
fn order(m: &VvcSeiMessages) -> Arc<VvcSeiProcessingOrder> {
    let VvcSeiPayload::ProcessingOrder(o) = codec(m, 0) else {
        panic!()
    };
    o
}

#[test]
fn processing_order_v4_and_vtm24_have_different_payload_type_widths() {
    // VTM 24.0 SEIwrite/SEIread use 13 rather than 12 bits. The first
    // entry in that encoding reads as type 73 under V4.
    malformed_field(213, VTM24, "entries[0].po_sei_payload_type", false);
    let raw = frame_then_transfer(213, SPO);
    let (m, t) = valid(Prefix, &raw);
    let o = order(&m);
    assert_eq!(o.po_id, 7);
    assert_eq!(
        o.po_for_human_viewing_idc,
        VvcProcessingSuitability::Suitable
    );
    assert!(o.po_breadth_first_flag && !o.ignored());
    assert_eq!(o.entries.len(), 2);
    for (i, e) in o.entries.iter().enumerate() {
        assert_eq!(
            e.po_sei_payload_type,
            [
                VvcProcessingType::AlternativeTransfer,
                VvcProcessingType::ContentLight
            ][i]
        );
        assert_eq!(e.po_sei_wrapping_flag, i == 1);
        assert_eq!(e.po_sei_processing_order as usize, i);
        assert!(e.prefix.is_none());
        let p = node(&t, &format!("entries[{i}].po_sei_payload_type"));
        assert_eq!(p.span.start, BitPos::new(5 + i as u32 * 3, 3));
        assert_eq!(p.span.effective_bits, 12);
        assert_eq!(t.node_at_bit(p.span.start), BitHit::Node(p.id));
    }
    assert_eq!(valid(Suffix, &raw).0.messages[0].data, SeiData::Opaque);
    for bits in [8, 10, 12, 16, 23, 24, 25, 26, 27, 39, 40, 48, 72, 73] {
        check_prefix(213, SPO, bits, true);
    }
    for bits in [9, 14, 22, 31, 38, 44] {
        check_prefix(213, SPO, bits, false)
    }
    let mut reserved = SPO.to_vec();
    reserved[1] |= 15;
    let o = order(&valid(Prefix, &frame_then_transfer(213, &reserved)).0);
    assert_eq!(o.po_reserved_zero_4bits, 15);
    assert!(!o.ignored());
}

fn stages(entries: &[(u16, u8, u8)]) -> Vec<u8> {
    let mut body = vec![7, 128, 2 * (entries.len() - 1) as u8 + 1];
    for &(kind, order, flags) in entries {
        body.extend(((u16::from(flags) << 13) | (kind << 1)).to_be_bytes());
        body.push(order);
    }
    body.push(0x40);
    body
}

#[test]
fn processing_order_type_set_precedence_and_subchain_limits() {
    let assigned: Vec<_> = (0..4096).filter_map(VvcProcessingType::from_code).collect();
    assert_eq!(assigned.len(), 25);
    assert_eq!(
        assigned
            .into_iter()
            .filter(|v| v.is_process())
            .map(|v| v as u16)
            .collect::<Vec<_>>(),
        [19, 47, 142, 155, 211, 226]
    );
    let full = stages(&[(147, 0, 0); 128]);
    let all = plain(Prefix, &frame_then_transfer(213, &full)).unwrap();
    assert_eq!(order(&all).entries.len(), 128);
    let good = stages(&[
        (155, 0, 2),
        (45, 1, 3),
        (150, 2, 1),
        (210, 2, 0),
        (211, 3, 3),
        (225, 4, 0),
    ]);
    assert_eq!(
        order(&valid(Prefix, &frame_then_transfer(213, &good)).0)
            .entries
            .len(),
        6
    );
    for entries in [
        &[(155, 0, 0)][..],
        &[(150, 0, 0), (153, 1, 0)],
        &[(45, 2, 0), (155, 3, 0), (153, 4, 0)],
        &[(155, 0, 0), (153, 0, 0)],
        &[(150, 1, 0), (45, 2, 0)],
        &[(210, 2, 0), (211, 2, 0)],
        &[(210, 2, 0)],
        &[(225, 2, 0), (19, 2, 0)],
        &[(226, 1, 0), (225, 1, 0)],
        &[(19, 2, 0), (147, 1, 0)],
        &[(19, 0, 1)],
        &[(4, 0, 2), (4, 1, 2), (5, 2, 1), (5, 2, 3)],
    ] {
        let result = plain(Prefix, &frame_then_transfer(213, &stages(entries))).unwrap();
        assert!(
            matches!(codec(&result, 0), VvcSeiPayload::Invalid(_)),
            "{entries:?}"
        );
    }
    let mut direct = stages(&[(4, 0, 0), (4, 0, 0)]);
    direct[7] |= 1;
    malformed_field(213, &direct, "entries[1].po_sei_prefix_flag", false);
    let mut bad = SPO.to_vec();
    bad[1] = 0x50;
    malformed_field(213, &bad, "po_for_machine_analysis_idc", false);
    malformed_field(213, &SPO[..7], "entries[1].po_sei_payload_type", true);
    bad[1] = 0;
    bad[9] = 0xc0;
    malformed_field(213, &bad, "po_complexity_info_present_flag", false);
}

#[test]
fn processing_order_prefix_bits_alignment_and_epb_positions() {
    // A 25-bit prefix of registered user data may end within a data byte.
    let payload = [7, 128, 1, 0, 9, 0, 24, 0, 0, 1, 0xff, 0x40];
    let raw = frame_then_transfer(213, &payload);
    let (m, t) = valid(Prefix, &raw);
    let info = order(&m);
    let p = info.entries[0].prefix.as_ref().unwrap();
    assert_eq!(p.bit_len(), 25);
    assert_eq!(&*p.po_sei_prefix_data_bit, &[0, 0, 1, 128]);
    assert!(p.matches(&[0, 0, 1, 129]));
    assert!(!p.matches(&[0, 0, 1, 127]) && !p.matches(&[0, 0, 1]));
    let bit = node(&t, "prefixes[0].bits[16].po_sei_prefix_data_bit");
    assert_eq!(
        bit.desc.semantics.domain,
        Some(wire_codec::ValueDomain::Contextual)
    );
    assert_eq!(raw[11], 3);
    assert_eq!(bit.span.start, BitPos::new(12, 0));
    assert_eq!(t.node_at_bit(bit.span.start), BitHit::Node(bit.id));
    assert_eq!(m.messages[1].rbsp_offset, 16);
    let mut bad = payload;
    bad[10] &= 0xfe;
    malformed_field(
        213,
        &bad,
        "prefixes[0].alignment[6].po_byte_alignment_bit_equal_to_one",
        false,
    );
    // Seven bits do not complete the ATC syntax element.
    malformed_field(
        213,
        &[7, 128, 1, 1, 39, 0, 6, 1, 64],
        "prefixes[0].bits[6].po_sei_prefix_data_bit",
        false,
    );
    let full = [&[7, 128, 1, 0, 9, 0, 255][..], &[0x51; 32], &[64]].concat();
    let v = order(&valid(Prefix, &frame_then_transfer(213, &full)).0);
    assert_eq!(v.entries[0].prefix.as_ref().unwrap().bit_len(), 256);
}

fn complexity(ty: u64, num: u64, max: u64) -> Vec<u8> {
    let mut b = MsbBitWriter::new();
    b.write_bit(true);
    b.write_bits(2, ty).unwrap();
    if ty != 2 {
        b.write_bits(2, 3).unwrap()
    }
    b.write_bits(6, num).unwrap();
    b.write_ue(max).unwrap();
    b.write_ue(0).unwrap();
    if !b.is_byte_aligned() {
        b.write_rbsp_trailing_bits();
    }
    let mut body = stages(&[(211, 0, 0)]);
    body.pop();
    body.extend(b.into_vec());
    body
}

#[test]
fn processing_order_reserved_complexity_is_decoded_but_ignored() {
    let largest = u64::from(u32::MAX) - 1;
    for (ty, count, ignored) in [(0, 52, false), (1, 40, false), (2, 53, true), (3, 0, true)] {
        let o = order(
            &valid(
                Prefix,
                &frame_then_transfer(213, &complexity(ty, count, largest)),
            )
            .0,
        );
        assert_eq!(o.ignored(), ignored);
        let c = o.complexity.unwrap();
        assert_eq!(c.po_log2_parameter_bit_length_minus3.is_some(), ty != 2);
        assert_eq!(u64::from(c.po_num_kmac_operations_idc), largest);
    }
    malformed_field(
        213,
        &complexity(2, 1, largest + 1),
        "complexity.po_num_kmac_operations_idc",
        false,
    );
}

const PON: &[u8] = &[0, 7, 0, 1, 144, 4, 1, 144, 0, 200];
fn nesting(m: &VvcSeiMessages) -> &VvcProcessingOrderNesting {
    let SeiData::Codec(VvcSeiPayload::ProcessingOrderNesting(pon)) = &m.messages[0].data else {
        panic!()
    };
    pon
}

#[test]
fn processing_order_nesting_vtm24_children_keep_physical_positions_and_no_outer_effects() {
    let (m, t) = valid(Prefix, &frame_then_transfer(214, PON));
    let pon = nesting(&m);
    assert_eq!(&*pon.pon_target_po_id, [7]);
    let [entry] = &*pon.entries else { panic!() };
    assert_eq!(entry.pon_processing_order, 1);
    let msg = &entry.message;
    assert_eq!(msg.header, SeiPayload { kind: 144, size: 4 });
    assert_eq!((msg.rbsp_offset, msg.interpreted_bits), (8, 32));
    let crate::VvcProcessingDetail::Parsed(data) = &msg.detail else {
        panic!()
    };
    assert!(matches!(
        data.as_ref(),
        SeiData::ContentLight(crate::ContentLight {
            max_content_light_level: 400,
            max_pic_average_light_level: 200
        })
    ));
    assert_eq!(m.content_light_at(msg.header, msg.rbsp_offset), None);
    assert!(m.layer_payloads(0).all(|(h, ..)| h.kind != 144));
    assert_eq!(
        m.pu_payloads()
            .filter(|(h, _)| h.kind == 144)
            .collect::<Vec<_>>(),
        [(msg.header, 8)]
    );
    assert_eq!(
        node(&t, "targets[0].pon_target_po_id").span.start,
        BitPos::new(3, 0)
    );
    let n = node(&t, "max_content_light_level");
    assert_eq!(n.span.start, BitPos::new(8, 0));
    assert_eq!(t.node_at_bit(n.span.start), BitHit::Node(n.id));
    // EPB both before payloadType and inside CLLI.
    let (m, t) = valid(
        Prefix,
        &frame_then_transfer(214, &[0, 0, 0, 0, 144, 4, 0, 0, 0, 1]),
    );
    assert_eq!(nesting(&m).entries[0].message.rbsp_offset, 8);
    assert_eq!(t.ebsp_escapes, [4, 11]);
    let n = node(&t, "max_pic_average_light_level");
    assert_eq!(n.span.start, BitPos::new(12, 0));
    assert_eq!(t.node_at_bit(n.span.start), BitHit::Node(n.id));
}

#[test]
fn processing_order_nesting_placement_child_and_parent_lengths() {
    use crate::VvcProcessingDetail::{Parsed, UnsupportedContainer};
    malformed_field(
        214,
        &[0, 7, 0, 1, 132, 3, 1, 0, 0],
        "entries[0].sei_pon_nested_message.payload_type",
        false,
    );
    malformed_field(
        214,
        &[0, 7, 1, 2, 42, 0, 1, 42, 0],
        "entries[1].pon_processing_order",
        false,
    );
    malformed_field(214, &[0, 7, 0], "entries[0].pon_processing_order", true);
    let suffix = |v: &[u8]| {
        let mut raw = vec![214, v.len() as u8];
        raw.extend(v);
        raw.push(0x80);
        rbsp_vec_to_ebsp_bytes(raw)
    };
    let bad = inspect(Suffix, &suffix(PON));
    assert!(matches!(
        codec(&bad.parsed.unwrap(), 0),
        VvcSeiPayload::Invalid(_)
    ));
    let (m, _) = valid(Suffix, &suffix(&[0, 7, 0, 0, 132, 4, 1, 0x80, 0x12, 0x34]));
    assert!(
        matches!(&nesting(&m).entries[0].message.detail,Parsed(data) if matches!(data.as_ref(),SeiData::Codec(VvcSeiPayload::DecodedPictureHash(_))))
    );
    assert_eq!(m.picture_hashes().iter().count(), 0);
    // Unassigned extended code, then two bounded envelopes. Never recurse.
    let (m, _) = valid(
        Prefix,
        &frame_then_transfer(
            214,
            &[
                0, 7, 2, 1, 255, 1, 1, 0xab, 1, 214, 1, 0xff, 2, 133, 1, 0xff,
            ],
        ),
    );
    let entries = &nesting(&m).entries;
    assert!(
        matches!(&entries[0].message.detail,Parsed(data) if matches!(data.as_ref(),SeiData::Opaque))
    );
    assert_eq!(entries[0].message.header.kind, 256);
    for e in &entries[1..] {
        assert_eq!(e.message.detail, UnsupportedContainer);
        assert_eq!(e.message.interpreted_bits, 0);
    }
    // A declared child cannot read into the following top-level message.
    let report = inspect(Prefix, &frame_then_transfer(214, &PON[..9]));
    let m = report.parsed.unwrap();
    assert!(matches!(codec(&m, 0), VvcSeiPayload::Invalid(_)));
    assert!(matches!(
        codec(&m, 1),
        VvcSeiPayload::AlternativeTransfer(_)
    ));
    assert!(!report.tree.diagnostics.is_empty());
    // A complete but malformed optional child leaves a subsequent child intact.
    let report = inspect(
        Prefix,
        &frame_then_transfer(214, &[0, 7, 1, 0, 144, 1, 0, 1, 147, 1, 18]),
    );
    let m = report.parsed.unwrap();
    let entries = &nesting(&m).entries;
    assert!(
        matches!(&entries[0].message.detail,Parsed(data) if matches!(data.as_ref(),SeiData::Codec(VvcSeiPayload::Invalid(_))))
    );
    assert!(
        matches!(&entries[1].message.detail,Parsed(data) if matches!(data.as_ref(),SeiData::Codec(VvcSeiPayload::AlternativeTransfer(_))))
    );
}

#[test]
fn processing_order_nesting_both_count_extrema_and_aggregate_work_limit() {
    let mut body = vec![255];
    body.extend(0..=u8::MAX);
    body.push(255);
    for i in 0..=u8::MAX {
        body.extend([i, 42, 0]);
    }
    let raw = frame_then_transfer(214, &body);
    let m = inspect(Prefix, &raw).parsed.unwrap();
    let pon = nesting(&m);
    assert_eq!(pon.entries.len(), 256);
    assert_eq!(pon.entries[255].pon_processing_order, 255);
    assert_eq!(pon.pon_target_po_id[255], 255);
    let mut packet = vec![214];
    packet.resize(1 + body.len() / 255, 255);
    packet.push((body.len() % 255) as u8);
    packet.extend(body);
    let count = VvcSeiMessages::MAX_LAYER_TARGETS / 512;
    let mut bytes = packet.repeat(count);
    let at_limit = plain(
        Prefix,
        &rbsp_vec_to_ebsp_bytes([bytes.as_slice(), &[0x80]].concat()),
    )
    .unwrap();
    assert_eq!(at_limit.targeted_ids, VvcSeiMessages::MAX_LAYER_TARGETS);
    assert!(at_limit.omitted_messages > 0);
    bytes.extend([214, PON.len() as u8]);
    bytes.extend(PON);
    bytes.push(0x80);
    assert!(plain(Prefix, &rbsp_vec_to_ebsp_bytes(bytes)).is_err());
}

#[test]
fn processing_order_nesting_repetition_survives_scalable_and_omitted_shells() {
    for skip in [0, MAX_SEI_MESSAGES] {
        let mut raw = [42, 1, 0x55].repeat(skip);
        let offset = raw.len() as u32;
        raw.extend([133, 13, 0x30, 214, 10]);
        raw.extend(PON);
        raw.push(0x80);
        let m = plain(Prefix, &rbsp_vec_to_ebsp_bytes(raw)).unwrap();
        assert_eq!(m.pu_payload_count(), 3);
        assert_eq!(
            m.pu_payloads()
                .map(|(h, o)| (h.kind, o - offset))
                .collect::<Vec<_>>(),
            [(133, 2), (214, 5), (144, 11)]
        );
        assert!(m.layer_payloads(0).all(|(h, ..)| h.kind != 144));
    }
}

#[test]
fn processing_order_nesting_exact_detail_budget_never_changes_validation() {
    let read = |budget| {
        wire_codec::decode_rbsp(PON, |c| {
            VvcProcessingOrderNesting::decode(c, Prefix, None, None, budget)
        })
        .unwrap()
    };
    let full = read(MAX_SEI_DETAIL_HEAP_BYTES);
    let exact = full.detail_bytes();
    assert_eq!(read(exact), full);
    let compact = read(exact - 1);
    let child = &compact.entries[0].message;
    assert_eq!(child.detail, crate::VvcProcessingDetail::Omitted);
    assert_eq!(
        (
            child.header.kind,
            child.header.size,
            child.rbsp_offset,
            child.interpreted_bits
        ),
        (144, 4, 6, 32)
    );
    assert!(compact.detail_bytes() < exact);
}

#[test]
fn processing_order_nesting_scope_and_headers_survive_the_omitted_scalable_wrapper() {
    use crate::{VvcProcessingDetail, VvcProcessingSignal};
    for skip in [0, MAX_SEI_MESSAGES] {
        let mut raw = [42, 1, 0x55].repeat(skip);
        let start = raw.len() as u32;
        raw.extend([133, 25, 0x28, 213, 10]);
        raw.extend(SPO);
        raw.extend([214, 10]);
        raw.extend(PON);
        raw.push(0x80);
        let m = plain(Prefix, &rbsp_vec_to_ebsp_bytes(raw)).unwrap();
        let mut records = m.processing_payloads(3);
        let (_, offset, layers, ids, VvcProcessingSignal::Order(spo)) = records.next().unwrap()
        else {
            panic!()
        };
        assert_eq!(
            (offset - start, layers, ids.len(), spo.po_id),
            (5, u64::MAX << 3, 0, 7)
        );
        let (_, offset, layers, ids, VvcProcessingSignal::Nesting(pon)) = records.next().unwrap()
        else {
            panic!()
        };
        assert_eq!((offset - start, layers, ids.len()), (17, u64::MAX << 3, 0));
        let child = &pon.entries[0].message;
        assert_eq!(
            (
                child.header.kind,
                child.header.size,
                child.rbsp_offset - start
            ),
            (144, 4, 23)
        );
        assert_eq!(
            matches!(child.detail, VvcProcessingDetail::Omitted),
            skip != 0
        );
        assert!(records.next().is_none());
    }
}

// H.274 §8.30.1.2. The samples use 23 (purpose and ID) and 7 (ID)
// significant bits, with one bits filling the last octet.
fn neural_stages(entries: &[(u16, u8, u8, Option<u32>)]) -> Vec<u8> {
    let mut data = stages(
        &entries
            .iter()
            .map(|&(t, s, w, _)| (t, s, w))
            .collect::<Vec<_>>(),
    );
    data.pop();
    for (i, &(kind, _, _, id)) in entries.iter().enumerate() {
        if let Some(id) = id {
            data[4 + i * 3] |= 1;
            let mut b = MsbBitWriter::new();
            let mut n = 0;
            if kind == 210 {
                b.write_bits(16, 1).unwrap();
                n += 16;
            }
            if id != u32::MAX {
                b.write_ue(id.into()).unwrap();
                n += 1 + 2 * (id + 1).ilog2();
            }
            data.push((n - 1) as u8);
            while !b.is_byte_aligned() {
                b.write_bit(true)
            }
            data.extend(b.into_vec());
        }
    }
    data.push(0x40);
    data
}

#[test]
fn processing_order_requires_a_later_activation_for_each_explicit_filter_id() {
    let c = (210, 0, 0, Some(7));
    let a = (211, 1, 4, Some(7));
    let x = (211, 2, 4, Some(8));
    let valid_order = |st: &[(u16, u8, u8, Option<u32>)]| {
        let raw = frame_then_transfer(213, &neural_stages(st));
        order(&valid(Prefix, &raw).0)
    };
    let v = valid_order(&[c, c, a, x]);
    let ids = |o: &VvcSeiProcessingOrder| {
        o.entries
            .iter()
            .map(|e| e.prefix.as_ref().and_then(|p| p.neural_filter_id()))
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&v), [Some(7), Some(7), Some(7), Some(8)]);
    // A characteristics prefix can stop at the purpose. An unprefixed
    // activation might still refer to this ID; it must occur later.
    assert_eq!(
        ids(&valid_order(&[(210, 0, 4, Some(u32::MAX)), x])),
        [None, Some(8)]
    );
    assert_eq!(
        ids(&valid_order(&[c, (211, 1, 4, None), x])),
        [Some(7), None, Some(8)]
    );
    for entries in [
        vec![c, x],
        vec![c, (211, 0, 0, Some(7)), x],
        vec![c, a, (210, 1, 4, Some(7)), x],
        vec![c, (211, 0, 4, None), x],
        vec![c, (210, 1, 4, Some(8)), x],
    ] {
        let payload = neural_stages(&entries);
        malformed_field(
            213,
            &payload,
            &format!(
                "prefixes[{}].bits[6].po_sei_prefix_data_bit",
                entries.len() - 1
            ),
            false,
        );
    }
    let max = u32::MAX - 1;
    let v = valid_order(&[(210, 0, 0, Some(max)), (211, 255, 0, Some(max))]);
    assert_eq!(ids(&v), [Some(max), Some(max)]);
}

#[test]
fn processing_order_omitted_neural_children_keep_only_chain_local_identity() {
    use crate::{VvcProcessingDetail, VvcProcessingNeural as Neural, VvcProcessingSignal};
    let mut body = vec![0, 7, 2, 0, 210, 5, 0, 1, 0x10, 0x80, 0xad];
    body.extend([1, 211, 3, 0x10, 0x85, 0x10, 1, 211, 1, 0x11]);
    for skip in [0, MAX_SEI_MESSAGES] {
        let mut raw = [42, 1, 0x55].repeat(skip);
        let start = raw.len() as u32;
        raw.extend([133, (body.len() + 3) as u8, 0x30, 214, body.len() as u8]);
        raw.extend_from_slice(&body);
        raw.push(0x80);
        let m = plain(Prefix, &rbsp_vec_to_ebsp_bytes(raw)).unwrap();
        assert_eq!(m.neural_payloads(0).count(), 0);
        let (_, _, _, _, VvcProcessingSignal::Nesting(pon)) =
            m.processing_payloads(0).next().unwrap()
        else {
            panic!()
        };
        let entry = |i: usize| &pon.entries[i].message;
        assert_eq!(
            entry(0).neural(),
            Some(Neural::Characteristics {
                id: 7,
                base: false,
                suitability: None
            })
        );
        assert_eq!(
            entry(1).neural(),
            Some(Neural::Activation {
                target_id: 7,
                base: false
            })
        );
        assert_eq!(entry(2).neural(), None);
        for (i, offset) in [11, 19, 25].into_iter().enumerate() {
            assert_eq!(entry(i).rbsp_offset, start + offset);
            assert_eq!(
                matches!(entry(i).detail, VvcProcessingDetail::Omitted),
                skip != 0
            );
        }
    }
}
