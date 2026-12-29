//! Independently packed H.274 §8.18.1 updates. VTM 24.0's
//! xParseSEIAnnotatedRegions reports the same fields for FULL.
use super::*;
use crate::{VvcRegionBox, VvcRegionBoxUpdate, VvcRegionUpdate};
use wire_codec::{BitWrite, MsbBitWriter};

// Three label updates and four objects. Two escapes inside the box fields.
const FULL: &[u8] = &[
    202, 34, 127, 240, 101, 110, 45, 85, 83, 0, 33, 0, 231, 140, 171, 0, 0, 128, 0, 0, 17, 42, 73,
    0, 0, 3, 0, 0, 3, 0, 2, 0, 2, 240, 0, 24, 33, 151, 128,
];

fn info(messages: &VvcSeiMessages) -> VvcAnnotatedRegions {
    let VvcSeiPayload::AnnotatedRegions(Some(parsed)) = codec(messages, 0) else {
        panic!()
    };
    parsed
}

#[test]
fn annotated_regions_keep_assignments_cancellations_and_independent_updates() {
    let (messages, tree) = valid(Prefix, FULL);
    assert_eq!(messages.messages[0].interpreted_bits, 271);
    assert!(messages.has_vcl_associated());
    let parsed = info(&messages);
    assert!(parsed.ar_not_optimized_for_viewing_flag && parsed.ar_true_motion_flag);
    assert!(parsed.ar_occluded_object_flag && parsed.ar_partial_object_flag_present_flag);
    assert_eq!(parsed.ar_object_confidence_length_minus1, Some(15));
    let labels = parsed.labels.as_ref().unwrap();
    assert_eq!(labels.ar_object_label_language.as_deref(), Some("en-US"));
    assert!(
        labels
            .updates
            .iter()
            .map(|u| (u.ar_label_idx, u.ar_label.as_deref()))
            .eq([(3, Some("猫")), (255, Some("")), (7, None)])
    );
    assert!(
        parsed
            .objects
            .iter()
            .map(|o| o.ar_object_idx)
            .eq([1, 2, 3, 4])
    );
    assert_eq!(
        parsed.objects[0].update,
        Some(VvcRegionUpdate {
            ar_object_label_idx: Some(3),
            bounding_box: VvcRegionBoxUpdate::Set(VvcRegionBox {
                ar_bounding_box_top: 0,
                ar_bounding_box_left: 0,
                ar_bounding_box_width: 4,
                ar_bounding_box_height: 5,
                ar_partial_object_flag: Some(true),
                ar_object_confidence: Some(49152)
            })
        })
    );
    assert_eq!(parsed.object_confidence(0), Some(0.75));
    assert!(parsed.object_confidence(1).is_none());
    assert!(parsed.object_confidence(4).is_none());
    assert_eq!(
        parsed.objects[1].update,
        Some(VvcRegionUpdate {
            ar_object_label_idx: None,
            bounding_box: VvcRegionBoxUpdate::Inherit
        })
    );
    assert_eq!(
        parsed.objects[2].update.unwrap().bounding_box,
        VvcRegionBoxUpdate::Cancel
    );
    assert!(parsed.objects[3].update.is_none());
    assert_eq!(
        messages.retained_heap_bytes(),
        buffer_bytes(&messages.messages)
            + size_of_val(&*labels.updates)
            + size_of_val(&*parsed.objects)
            + 8
    );

    for (path, byte, bit, len, expected) in [
        ("ar_cancel_flag", 2, 0, 1, SyntaxValue::Bool(false)),
        (
            "ar_object_confidence_length_minus1",
            2,
            7,
            4,
            SyntaxValue::UInt(15),
        ),
        (
            "labels.ar_object_label_language",
            4,
            0,
            48,
            SyntaxValue::Text("en-US".into()),
        ),
        (
            "labels.updates[0].ar_label",
            12,
            0,
            32,
            SyntaxValue::Text("猫".into()),
        ),
        (
            "labels.updates[1].ar_label_idx",
            16,
            0,
            17,
            SyntaxValue::UInt(255),
        ),
        (
            "labels.updates[1].ar_label",
            19,
            0,
            8,
            SyntaxValue::Text("".into()),
        ),
        (
            "labels.updates[2].ar_label_cancel_flag",
            20,
            7,
            1,
            SyntaxValue::Bool(true),
        ),
        ("ar_num_object_updates", 21, 0, 5, SyntaxValue::UInt(4)),
        (
            "objects[0].update.ar_object_label_idx",
            22,
            2,
            5,
            SyntaxValue::UInt(3),
        ),
        (
            "objects[0].update.bounding_box.ar_bounding_box_left",
            26,
            1,
            16,
            SyntaxValue::UInt(0),
        ),
        (
            "objects[0].update.bounding_box.ar_bounding_box_width",
            29,
            1,
            16,
            SyntaxValue::UInt(4),
        ),
        (
            "objects[0].update.bounding_box.ar_object_confidence",
            33,
            2,
            16,
            SyntaxValue::UInt(49152),
        ),
        (
            "objects[3].ar_object_cancel_flag",
            37,
            6,
            1,
            SyntaxValue::Bool(true),
        ),
    ] {
        let item = node(&tree, path);
        assert_eq!(item.span.start, BitPos::new(byte, bit), "{path}");
        assert_eq!(item.span.effective_bits, len);
        assert_eq!(item.value, expected);
        assert_eq!(tree.node_at_bit(item.span.start), BitHit::Node(item.id));
        assert!(
            item.semantics()
                .refs()
                .any(|r| r.spec == &media_standards::H274_V4 && r.clause == Some("8.18.1"))
        );
    }
    assert_eq!(tree.ebsp_escapes, [25, 28]);
    for (byte, name) in [(25, "ar_bounding_box_top"), (28, "ar_bounding_box_left")] {
        assert_eq!(
            tree.node_at_bit(BitPos::new(byte, 0)),
            BitHit::EmulationPreventionByte {
                byte,
                enclosing_node: Some(node(&tree, name).id)
            }
        );
    }
}

#[test]
fn annotated_regions_are_prefix_only_including_nesting_and_indication_boundaries() {
    let mut nested = vec![133, 37, 0x30];
    nested.extend(FULL);
    let (outer, _) = valid(Prefix, &nested);
    let VvcSeiPayload::ScalableNesting(wrapper) = codec(&outer, 0) else {
        panic!()
    };
    assert_eq!(info(&wrapper.nested), info(&plain(Prefix, FULL).unwrap()));
    let (suffix, tree) = valid(Suffix, FULL);
    assert!(matches!(suffix.messages[0].data, SeiData::Opaque));
    assert_eq!(suffix.messages[0].interpreted_bits, 0);
    assert_eq!(
        node(&tree, "payload_type").meaning.as_deref(),
        Some("reserved_message")
    );
    assert!(tree.find_by_path("ar_cancel_flag").is_none());
    let (cancel, tree) = valid(Prefix, &[202, 1, 0xc0, 0x80]);
    assert!(matches!(
        codec(&cancel, 0),
        VvcSeiPayload::AnnotatedRegions(None)
    ));
    assert!(tree.find_by_path("ar_true_motion_flag").is_none());
    let body = wire_codec::ebsp::unescape_ebsp_to_rbsp(&FULL[2..FULL.len() - 1]);
    for (bits, expected) in [
        (1, true),
        (7, true),
        (8, false),
        (11, true),
        (16, true),
        (24, false),
        (63, false),
        (64, true),
        (66, false),
        (69, true),
        (80, true),
        (104, false),
        (112, true),
        (128, false),
        (129, true),
        (136, true),
        (144, true),
        (169, true),
        (170, false),
        (185, true),
        (234, true),
        (249, false),
        (250, true),
        (271, true),
        (272, false),
    ] {
        check_prefix(202, &body, bits, expected);
    }
}

#[test]
fn annotated_regions_validate_strings_padding_and_truncation_locally() {
    let body = wire_codec::ebsp::unescape_ebsp_to_rbsp(&FULL[2..FULL.len() - 1]);
    for (index, byte, path) in [
        (1, 0xf8, "labels.language_alignment[0].ar_bit_equal_to_zero"),
        (
            9,
            0x10,
            "labels.updates[0].label_alignment[0].ar_bit_equal_to_zero",
        ),
        (10, 0xff, "labels.updates[0].ar_label"),
        (2, 0xff, "labels.ar_object_label_language"),
    ] {
        let mut changed = body.to_vec();
        changed[index] = byte;
        malformed_field(202, &changed, path, false);
    }
    for (len, path) in [
        (7, "labels.ar_object_label_language"),
        (13, "labels.updates[0].ar_label"),
        (21, "objects[0].update.ar_bounding_box_cancel_flag"),
        (24, "objects[0].update.bounding_box.ar_bounding_box_left"),
        (30, "objects[0].update.bounding_box.ar_object_confidence"),
    ] {
        malformed_field(202, &body[..len], path, true);
    }
    let tagged = |t: &str| [&body[..2], t.as_bytes(), &body[7..]].concat();
    for tag in ["", "en_US", "de-1901-1901", "x-"] {
        malformed_field(202, &tagged(tag), "labels.ar_object_label_language", false);
    }
    let tag = format!("x{}-Z", "-aabbccdd".repeat(28));
    assert_eq!(tag.len(), 255);
    let parsed = info(&valid(Prefix, &frame_then_transfer(202, &tagged(&tag))).0);
    assert_eq!(
        parsed.labels.unwrap().ar_object_label_language.as_deref(),
        Some(tag.as_str())
    );
    malformed_field(
        202,
        &tagged(&(tag + "z")),
        "labels.ar_object_label_language",
        false,
    );
    let label = |s: &str| [&body[..10], s.as_bytes(), &body[13..]].concat();
    let exact = "猫".repeat(85);
    let parsed = info(&valid(Prefix, &frame_then_transfer(202, &label(&exact))).0);
    assert_eq!(
        parsed.labels.unwrap().updates[0].ar_label.as_deref(),
        Some(exact.as_str())
    );
    malformed_field(
        202,
        &label(&(exact + "x")),
        "labels.updates[0].ar_label",
        false,
    );
}

fn payload(mut b: MsbBitWriter) -> Vec<u8> {
    if !b.is_byte_aligned() {
        b.write_bit(true);
    }
    b.into_vec()
}

#[test]
fn every_annotated_region_count_or_identifier_has_an_independent_limit() {
    // Prefix up to (but not including) the indicated ue(v) field.
    for (prefix, path) in [
        ("00000100", "labels.ar_num_label_updates"),
        ("00000100010", "labels.updates[0].ar_label_idx"),
        ("0000000", "ar_num_object_updates"),
        ("0000000010", "objects[0].ar_object_idx"),
        ("000001001010101", "objects[0].update.ar_object_label_idx"),
    ] {
        let mut b = MsbBitWriter::new();
        for bit in prefix.bytes() {
            b.write_bit(bit == b'1');
        }
        b.write_ue(256).unwrap();
        malformed_field(202, &payload(b), path, false);
    }
    let mut b = MsbBitWriter::new();
    b.write_bits(8, 4).unwrap(); // Labels, unspecified language.
    b.write_ue(255).unwrap();
    for _ in 0..255 {
        b.write_ue(255).unwrap();
        b.write_bit(true);
    }
    b.write_ue(255).unwrap();
    for _ in 0..255 {
        b.write_ue(255).unwrap();
        b.write_bits(2, 1).unwrap(); // Update tracked object's label.
        b.write_ue(255).unwrap();
        b.write_bit(false);
    }
    let bytes = frame_then_transfer(202, &payload(b));
    let parsed = info(&plain(Prefix, &bytes).unwrap());
    let labels = parsed.labels.unwrap();
    assert!(labels.ar_object_label_language.is_none());
    assert_eq!(labels.updates.len(), 255);
    assert_eq!(parsed.objects.len(), 255);
    assert_eq!(parsed.objects[254].ar_object_idx, 255);
    assert_eq!(
        parsed.objects[254].update.unwrap().ar_object_label_idx,
        Some(255)
    );
}

#[test]
fn annotated_regions_zero_extents_and_all_confidence_widths_are_exact() {
    for width in 0..=16u32 {
        let mut b = MsbBitWriter::new();
        b.write_bits(7, u64::from(width > 0)).unwrap();
        if width > 0 {
            b.write_bits(4, u64::from(width - 1)).unwrap();
        }
        b.write_ue(1).unwrap();
        b.write_ue(0).unwrap();
        b.write_bits(3, 2).unwrap(); // Update object, signal box, keep it.
        b.write_bits(64, 0).unwrap();
        if width > 0 {
            b.write_bits(width, 1 << (width - 1)).unwrap();
        }
        let (values, tree) = valid(Prefix, &frame_then_transfer(202, &payload(b)));
        let parsed = info(&values);
        assert!(parsed.labels.is_none());
        assert!(tree.find_by_path("ar_object_label_update_flag").is_none());
        assert!(tree.find_by_path("ar_partial_object_flag").is_none());
        assert_eq!(parsed.object_confidence(0), (width > 0).then_some(0.5));
        let VvcRegionBoxUpdate::Set(rect) = parsed.objects[0].update.unwrap().bounding_box else {
            panic!()
        };
        assert_eq!(
            (rect.ar_bounding_box_width, rect.ar_bounding_box_height),
            (0, 0)
        );
        assert_eq!(rect.ar_partial_object_flag, None);
    }
}

#[test]
fn annotated_region_detail_omission_keeps_late_invalid_text_in_the_wire_tree() {
    // Long labels exhaust the heap allowance before the descriptor count.
    let mut b = MsbBitWriter::new();
    b.write_bits(8, 4).unwrap();
    b.write_ue(255).unwrap();
    for id in 0..255 {
        b.write_ue(id).unwrap();
        b.write_bit(false);
        while !b.is_byte_aligned() {
            b.write_bit(false);
        }
        b.write_bytes(&[b'x'; 255]).unwrap();
        b.write_bits(8, 0).unwrap();
    }
    b.write_ue(0).unwrap();
    let cost = 255 * (size_of::<crate::VvcRegionLabel>() + 255);
    let limit = MAX_SEI_DETAIL_HEAP_BYTES / cost;
    let msg = frame_then_transfer(202, &payload(b));
    let mut bytes = msg[..msg.len() - 4].repeat(limit + 1);
    let mut invalid = FULL.to_vec();
    invalid[12] = 0xff;
    bytes.extend(&invalid);
    let report = inspect(Prefix, &bytes);
    let values = report.parsed.unwrap();
    assert_eq!(values.messages.len(), limit);
    assert_eq!(values.omitted_messages, 2);
    let field = node(
        &report.tree,
        &format!(
            "message[{}].payload.annotated_regions.labels.updates[0].ar_label",
            limit + 1
        ),
    );
    assert_eq!(field.status, NodeStatus::Invalid);
    assert_eq!(
        field.span.start,
        BitPos::new(u32::try_from(bytes.len() - FULL.len() + 12).unwrap(), 0)
    );
    assert_eq!(report.tree.diagnostics[0].node_id, field.id);
}

#[test]
fn annotated_regions_summary_tracks_exact_logical_offsets_through_omitted_wrappers() {
    use crate::VvcAnnotatedRegionsRef::*;
    let expected = info(&plain(Prefix, FULL).unwrap()).summary();
    assert_eq!(expected.minimum_size, (4, 5));
    assert!(expected.format.occluded && expected.format.partial_present);
    assert_eq!(expected.format.confidence_bits, Some(16));
    let raw = wire_codec::ebsp::unescape_ebsp_to_rbsp(&FULL[..FULL.len() - 1]);
    for n in [0, MAX_SEI_MESSAGES] {
        let mut body = [42, 1, 0x59].repeat(n);
        body.extend([133, 37, 0x30]);
        body.extend(&*raw);
        body.extend([202, 1, 0xc0, 0x80]);
        let values = plain(Prefix, &rbsp_vec_to_ebsp_bytes(body)).unwrap();
        let mut payloads = values.layer_payloads(1);
        let (h, offset, _, _) = payloads.next().unwrap();
        assert_eq!(offset, (3 * n + 5) as u32);
        let local = values.annotated_regions_at(h, offset).unwrap();
        assert_eq!(local.summary(), Some(expected));
        if n == 0 {
            assert!(matches!(local, Detail(_)))
        } else {
            assert_eq!(local, Summary(expected))
        }
        assert!(values.annotated_regions_at(h, offset + 1).is_none());
        let (h, offset, _, _) = payloads.next().unwrap();
        assert_eq!(values.annotated_regions_at(h, offset), Some(Cancelled));
        assert!(payloads.next().is_none());
    }
    for (placement, raw) in [(Suffix, FULL), (Prefix, &[202, 1, 0x7f, 0x80][..])] {
        let sei = plain(placement, raw).unwrap();
        let m = &sei.messages[0];
        assert!(sei.annotated_regions_at(m.header, m.rbsp_offset).is_none());
    }
}
