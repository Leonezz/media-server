use super::*;

fn message(target: u16, n: u16, bytes: &[u8]) -> Vec<u8> {
    let mut payload = vec![201, u8::try_from(bytes.len() + 5).unwrap()];
    payload.extend(target.to_be_bytes());
    payload.push(0);
    payload.extend((n - 1).to_be_bytes());
    payload.extend(bytes);
    payload
}

fn nal(parts: &[&[u8]]) -> Vec<u8> {
    let mut rbsp = parts.concat();
    rbsp.push(0x80);
    rbsp_vec_to_ebsp_bytes(rbsp).to_vec()
}

#[test]
fn manifest_descriptions_and_unaligned_prefixes_retain_data_without_padding() {
    let manifest = [200, 8, 0, 2, 0, 45, 1, 0, 4, 2];
    // fp_arrangement_id = ue(1) and the same ID followed by the cancel flag.
    let packed = [201, 9, 0, 45, 1, 0, 2, 0x5f, 0, 3, 0x5f];
    let bytes = nal(&[&manifest, &packed, &message(4, 9, &[0x26, 0xff])]);
    let (sei, tree) = valid(Prefix, &bytes);
    sei.validate_composition(false).unwrap();
    let VvcSeiPayload::Manifest(m) = codec(&sei, 0) else {
        panic!()
    };
    assert_eq!(m.entries.len(), 2);
    assert_eq!(
        m.entries[0].manifest_sei_description,
        VvcManifestDescription::Necessary
    );
    assert_eq!(
        m.entries[1],
        VvcManifestEntry {
            manifest_sei_payload_type: 4,
            manifest_sei_description: VvcManifestDescription::Unnecessary
        }
    );
    let field = node(
        &tree,
        "message[0].payload.sei_manifest.entry[1].manifest_sei_payload_type",
    );
    assert_eq!(field.value, SyntaxValue::UInt(4));
    assert_eq!(field.span.byte_range(), 7..9);
    assert_eq!(tree.node_at_bit(field.span.start), BitHit::Node(field.id));
    let VvcSeiPayload::PrefixIndication(p) = codec(&sei, 1) else {
        panic!()
    };
    assert_eq!(p.prefix_sei_payload_type, 45);
    assert_eq!(p.indications.len(), 2);
    for (i, value) in [0x40, 0x50].into_iter().enumerate() {
        let item = &p.indications[i];
        assert_eq!(item.bit_len(), i as u32 + 3);
        assert_eq!(&*item.sei_prefix_data_bit, &[value]);
        let data = node(
            &tree,
            &format!(
                "message[1].payload.sei_prefix_indication.indication[{i}].sei_prefix_data_bit"
            ),
        );
        assert_eq!(data.span.effective_bits, item.bit_len());
        assert_eq!(tree.node_at_bit(data.span.start), BitHit::Node(data.id));
    }
    let VvcSeiPayload::PrefixIndication(p) = codec(&sei, 2) else {
        panic!()
    };
    assert_eq!(&*p.indications[0].sei_prefix_data_bit, &[0x26, 0x80]);
    let (sei, _) = valid(Suffix, &bytes);
    assert!(
        sei.messages
            .iter()
            .all(|m| matches!(m.data, SeiData::Opaque))
    );
}

#[test]
fn unknown_target_preserves_packed_bits_and_physical_escape() {
    let raw = [201, 8, 0, 228, 0, 0, 21, 0, 0, 3, 3, 0x80];
    let (sei, tree) = valid(Prefix, &raw);
    let VvcSeiPayload::PrefixIndication(p) = codec(&sei, 0) else {
        panic!()
    };
    assert_eq!(p.indications[0].bit_len(), 22);
    assert_eq!(&*p.indications[0].sei_prefix_data_bit, &[0, 0, 0]);
    let data = node(&tree, "sei_prefix_data_bit");
    assert_eq!(data.span.byte_range(), 7..11);
    assert_eq!(data.span.effective_bits, 22);
    assert_eq!(
        tree.node_at_bit(BitPos::new(9, 0)),
        BitHit::EmulationPreventionByte {
            byte: 9,
            enclosing_node: Some(data.id)
        }
    );
    assert_eq!(tree.node_at_bit(BitPos::new(10, 5)), BitHit::Node(data.id));
    let pad = node(&tree, "alignment[0].byte_alignment_bit_equal_to_one");
    assert_eq!(pad.span.start, BitPos::new(10, 6));
}

#[test]
fn boundaries_do_not_consume_the_next_message_or_use_padding_as_syntax() {
    let cases = [
        message(228, 16, &[0xff]), // one whole byte left before a valid message
        message(201, 9, &[0, 0xff]),
        message(130, 6, &[0x13]),
        message(133, 6, &[0x07]),
        message(133, 9, &[0x30, 0xff]), // partial nested payloadType
        message(133, 16, &[0x30, 133]), // recursive nesting
        message(133, 39, &[0x30, 144, 4, 0, 1]), // partial nested u(16)
        message(0, 5, &[0x87]),
        message(153, 4, &[0x5f]),    // part of gcmp_packing_type
        message(155, 7, &[0x41]),    // part of rwp_reserved_zero_5bits
        message(156, 9, &[0, 0x7f]), // part of omni_viewport_id
        message(45, 2, &[0x7f]),     // partial Exp-Golomb
        message(45, 4, &[0x5e]),     // zero alignment bit
        message(144, 15, &[0, 1]),
        message(144, 17, &[0, 1, 0xff]),
        message(147, 16, &[16, 0]),
        message(4, 9, &[0xff, 0xff]), // partial country extension
        message(5, 127, &[0xff; 16]),
        message(3, 8, &[0xfe]),
        message(145, 1, &[0xff]),
        vec![200, 8, 0, 2, 0, 4, 1, 0, 4, 3],
        vec![200, 5, 0, 2, 0, 4, 3],
        vec![201, 6, 0, 228, 0, 0, 8, 0xff],
    ];
    for bad in cases {
        let report = inspect(Prefix, &nal(&[&bad, &message(129, 1, &[0xff])]));
        let sei = report.parsed.unwrap();
        assert!(
            matches!(codec(&sei, 0), VvcSeiPayload::Invalid(_)),
            "{bad:?}"
        );
        assert!(matches!(codec(&sei, 1), VvcSeiPayload::PrefixIndication(_)));
        assert!(!report.tree.diagnostics.is_empty(), "{bad:?}");
    }
    for good in [
        message(137, 160, &[0; 20]), // ends before min_display_mastering_luminance
        message(132, 32, &[0x91, 0, 0x76, 0]), // reserved hash type
        message(201, 16, &[0, 4]),
        message(201, 41, &[0, 4, 0, 0, 7, 0x7f]),
        message(130, 7, &[0x11]),
        message(133, 3, &[0x3f]),
        message(133, 32, &[0x30, 129, 1, 0xc0]),
        message(133, 40, &[0x30, 144, 4, 0, 0]),
        message(0, 7, &[0x81]),
        message(4, 8, &[0xff]),
        message(4, 17, &[0xff, 0, 0xff]),
        message(144, 16, &[0, 0]),
        message(5, 129, &[0x7f; 17]),
        message(45, 5, &[0x5f]),
        message(153, 5, &[0x57]),
        message(155, 8, &[0x40]),
        message(156, 10, &[0, 0x7f]),
    ] {
        valid(Prefix, &nal(&[&good]));
    }
}

#[test]
fn full_mastering_display_prefix_obeys_the_same_luminance_constraint() {
    let mut display = [0; 24];
    display[16..].copy_from_slice(&50_000_u32.to_be_bytes().repeat(2));
    let bad = inspect(Prefix, &nal(&[&message(137, 192, &display)]));
    assert!(matches!(
        codec(&bad.parsed.unwrap(), 0),
        VvcSeiPayload::Invalid(_)
    ));
    assert!(!bad.tree.diagnostics.is_empty());
    display[23] -= 1;
    valid(Prefix, &nal(&[&message(137, 192, &display)]));
}

#[test]
fn nal_order_uniqueness_and_reserved_descriptions_are_distinct() {
    let manifest = [200, 5, 0, 1, 0, 4, 0xff];
    let a = message(4, 8, &[0x35]);
    let b = message(129, 1, &[0xff]);
    let (sei, _) = valid(Prefix, &nal(&[&manifest, &a]));
    let VvcSeiPayload::Manifest(m) = codec(&sei, 0) else {
        panic!()
    };
    assert_eq!(
        m.entries[0].manifest_sei_description,
        VvcManifestDescription::Reserved(255)
    );
    for parts in [
        [&manifest[..], &b[..]],
        [&a, &manifest],
        [&manifest, &manifest],
        [&a, &a],
        [&[200, 5, 0, 1, 0, 4, 0], &a],
        [&a, &[147, 1, 16]],
        [&[200, 2, 0, 0], &a],
    ] {
        let sei = plain(Prefix, &nal(&parts)).unwrap();
        assert!(
            matches!(
                sei.validate_composition(false),
                Err(SeiError::Message { index: 1, .. })
            ),
            "{parts:?}"
        );
    }
    valid(Prefix, &nal(&[&a, &b]));
    valid(Prefix, &nal(&[&[200, 2, 0, 0]]));
}

#[test]
fn maximum_counts_and_large_prefixes_remain_bounded_and_queryable() {
    // 256 prefixes of 65536 bits each. Only the target and exact payload
    // address need to survive the optional detail limit.
    let mut body = vec![0, 228, 255];
    for _ in 0..=u8::MAX {
        body.extend([0xff, 0xff]);
        body.extend([0x5a; 8192]);
    }
    let mut raw = vec![201];
    raw.extend(std::iter::repeat_n(255, body.len() / 255));
    raw.push((body.len() % 255) as u8);
    let offset = raw.len() as u32;
    raw.extend(&body);
    let first = message(129, 1, &[0xff]);
    let bytes = nal(&[&raw, &first]);
    let sei = plain(Prefix, &bytes).unwrap();
    assert!(sei.messages.is_empty());
    assert_eq!(sei.omitted_messages, 2);
    assert!(sei.retained_heap_bytes() < 4096);
    assert_eq!(
        sei.declarations().collect::<Vec<_>>(),
        [
            (
                SeiPayload {
                    kind: 201,
                    size: body.len() as u32
                },
                offset,
                VvcSeiDeclaration::PrefixIndication(228)
            ),
            (
                SeiPayload { kind: 201, size: 6 },
                raw.len() as u32 + 2,
                VvcSeiDeclaration::PrefixIndication(129)
            ),
        ]
    );
    let duplicate = plain(Prefix, &nal(&[&raw, &message(228, 1, &[0xff])])).unwrap();
    assert!(duplicate.validate_composition(false).is_err());
}

#[test]
fn truncated_prefixes_and_duplicate_manifest_ids_point_to_their_fields() {
    for (raw, field) in [
        (message(45, 2, &[0x7f]), "sei_prefix_data_bit"),
        (message(45, 4, &[0x57]), "byte_alignment_bit_equal_to_one"),
        (
            vec![200, 8, 0, 2, 0, 4, 1, 0, 4, 3],
            "entry[1].manifest_sei_payload_type",
        ),
    ] {
        let output = inspect(Prefix, &nal(&[&raw]));
        assert!(matches!(
            codec(&output.parsed.unwrap(), 0),
            VvcSeiPayload::Invalid(_)
        ));
        let item = node(&output.tree, field);
        assert_eq!(item.status, NodeStatus::Invalid);
        assert_eq!(
            output.tree.node_at_bit(item.span.start),
            BitHit::Node(item.id)
        );
    }
}
