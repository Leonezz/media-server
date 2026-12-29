//! Independently packed H.274 §8.33 vectors.
use super::*;
use crate::{VvcObjectMaskBounds, VvcObjectMaskLabels, VvcObjectMasks};
use wire_codec::{BitWrite, MsbBitWriter};

// Three auxiliary pictures. Two labelled masks with an explicit box
// crossing three escapes, one inherited picture and one empty update.
const FULL: &[u8] = &[
    217, 27, 90, 229, 60, 101, 110, 0, 176, 26, 1, 0, 0, 3, 0, 0, 3, 0, 0, 3, 0, 0, 214, 231, 140,
    171, 0, 192, 96, 0, 0, 112, 128,
];

fn info(messages: &VvcSeiMessages) -> VvcObjectMaskInfo {
    let VvcSeiPayload::ObjectMaskInfo(Some(value)) = codec(messages, 0) else {
        panic!()
    };
    value
}

#[test]
fn object_mask_syntax_is_shared_by_prefix_suffix_and_nesting() {
    let (messages, tree) = valid(Prefix, FULL);
    assert_eq!(messages.messages[0].interpreted_bits, 211);
    let parsed = info(&messages);
    assert_eq!(info(&valid(Suffix, FULL).0), parsed);
    let mut nested = vec![133, 30, 0x30];
    nested.extend(FULL);
    let (outer, _) = valid(Prefix, &nested);
    let VvcSeiPayload::ScalableNesting(wrapper) = codec(&outer, 0) else {
        panic!()
    };
    assert_eq!(info(&wrapper.nested), parsed);
    assert!(parsed.omi_persistence_flag);
    assert_eq!(
        parsed.omi_mask_label_language,
        VvcObjectMaskLabels::Language("en".into())
    );
    let first = parsed.pictures[0].as_ref().unwrap();
    assert_eq!(first.omi_aux_sample_tolerance, Some(1));
    assert_eq!(
        first.masks.bounds(),
        VvcObjectMaskBounds {
            has_continuation: true,
            count: 2,
            max_sample: 3,
            right: 1,
            bottom: 1
        }
    );
    let VvcObjectMasks::Explicit(masks) = &first.masks else {
        panic!()
    };
    assert!(masks[0].omi_mask_id_new_object_flag);
    assert_eq!(masks[0].omi_mask_depth, Some(11));
    assert_eq!(masks[0].omi_mask_label.as_deref(), Some("猫"));
    assert!(!masks[1].omi_mask_id_new_object_flag);
    assert_eq!(masks[1].omi_mask_label.as_deref(), Some(""));
    assert!(masks[1].bounding_box.is_none());
    assert_eq!(parsed.mask_id(0, 0), Some(2));
    assert_eq!(parsed.mask_confidence(0, 0), Some(0.75));
    assert_eq!(parsed.mask_confidence(0, 1), Some(0.0));
    assert!(parsed.pictures[1].is_none());
    assert!(parsed.mask_id(1, 0).is_none());
    let empty = parsed.pictures[2].as_ref().unwrap();
    assert_eq!(empty.omi_aux_sample_tolerance, None);
    assert_eq!(empty.masks.bounds(), VvcObjectMaskBounds::default());
    assert_eq!(
        messages.retained_heap_bytes(),
        buffer_bytes(&messages.messages)
            + size_of_val(&*parsed.pictures)
            + size_of_val(&**masks)
            + 5
    );
    for (path, byte, bit, n, expected) in [
        (
            "omi_mask_label_language",
            5,
            0,
            24,
            SyntaxValue::Text("en".into()),
        ),
        (
            "pictures[0].omi_num_masks_in_pic",
            8,
            1,
            3,
            SyntaxValue::UInt(2),
        ),
        (
            "pictures[0].masks[0].bounding_box.omi_mask_width_minus1",
            17,
            0,
            16,
            SyntaxValue::UInt(0),
        ),
        (
            "pictures[0].masks[0].omi_mask_label",
            23,
            0,
            32,
            SyntaxValue::Text("猫".into()),
        ),
        (
            "pictures[0].masks[1].omi_aux_sample_value",
            27,
            3,
            8,
            SyntaxValue::UInt(3),
        ),
        (
            "pictures[1].omi_mask_pic_update_flag",
            31,
            0,
            1,
            SyntaxValue::Bool(false),
        ),
        (
            "pictures[2].omi_num_masks_in_pic",
            31,
            2,
            1,
            SyntaxValue::UInt(0),
        ),
    ] {
        let item = node(&tree, path);
        assert_eq!(item.span.start, BitPos::new(byte, bit), "{path}");
        assert_eq!(item.span.effective_bits, n);
        assert_eq!(item.value, expected);
        assert_eq!(tree.node_at_bit(item.span.start), BitHit::Node(item.id));
        assert!(
            item.semantics()
                .refs()
                .any(|r| r.spec == &media_standards::H274_V4 && r.clause == Some("8.33.1"))
        );
    }
    assert_eq!(tree.ebsp_escapes, [13, 16, 19]);
    assert!(
        tree.find_by_path("pictures[2].omi_aux_sample_tolerance")
            .is_none()
    );
    let (cancelled, _) = valid(Suffix, &[217, 1, 0xc0, 0x80]);
    assert!(matches!(
        codec(&cancelled, 0),
        VvcSeiPayload::ObjectMaskInfo(None)
    ));
}

fn frame(body: &[u8]) -> Vec<u8> {
    let mut msg = vec![217];
    msg.resize(1 + body.len() / 255, 255);
    msg.push((body.len() % 255) as u8);
    msg.extend(body);
    msg.extend([147, 1, 18, 0x80]);
    rbsp_vec_to_ebsp_bytes(msg).to_vec()
}

fn invalid(body: &[u8], path: &str, truncated: bool) {
    let report = inspect(Prefix, &frame(body));
    let values = report.parsed.unwrap();
    assert!(
        matches!(codec(&values, 0), VvcSeiPayload::Invalid(_)),
        "{path}"
    );
    assert!(matches!(
        codec(&values, 1),
        VvcSeiPayload::AlternativeTransfer(_)
    ));
    let field = node(&report.tree, path);
    assert_eq!(
        field.status,
        if truncated {
            NodeStatus::Truncated
        } else {
            NodeStatus::Invalid
        },
        "{path}"
    );
    assert_eq!(report.tree.diagnostics[0].node_id, field.id);
    assert_eq!(report.tree.diagnostics[0].span, field.span);
}

#[test]
fn language_tags_use_rfc5646_without_normalizing_the_input() {
    let body = wire_codec::ebsp::unescape_ebsp_to_rbsp(&FULL[2..FULL.len() - 1]);
    assert_eq!(&body[3..6], b"en\0");
    let tagged = |tag: &str| [&body[..3], tag.as_bytes(), &body[5..]].concat();
    for tag in ["zh-Hant-TW", "i-klingon", "en-US-u-ca-gregory-x-Example"] {
        let report = inspect(Prefix, &frame(&tagged(tag)));
        let decoded = info(&report.parsed.unwrap());
        assert_eq!(
            decoded.omi_mask_label_language,
            VvcObjectMaskLabels::Language(tag.into())
        );
    }
    for tag in [
        "en_US",
        "en-",
        "i",
        "de-1901-1901",
        "en-a-xxx-A-yyy",
        "中文",
    ] {
        invalid(&tagged(tag), "omi_mask_label_language", false);
    }
}

#[test]
fn object_mask_errors_stay_in_the_offending_field_and_message() {
    let body = wire_codec::ebsp::unescape_ebsp_to_rbsp(&FULL[2..FULL.len() - 1]);
    for (i, v, path) in [
        (2, 0x3e, "language_alignment[0].omi_bit_equal_to_zero_a"),
        (3, 0, "omi_mask_label_language"),
        (3, 0xff, "omi_mask_label_language"),
        (
            17,
            215,
            "pictures[0].masks[0].label_alignment[0].omi_bit_equal_to_zero_b",
        ),
        (18, 0xff, "pictures[0].masks[0].omi_mask_label"),
        (22, 128, "pictures[0].masks[1].omi_mask_id"),
        (23, 64, "pictures[0].masks[1].omi_aux_sample_value"),
    ] {
        let mut changed = body.to_vec();
        changed[i] = v;
        invalid(&changed, path, false);
    }
    invalid(&body[..5], "omi_mask_label_language", true);
    invalid(&body[..21], "pictures[0].masks[0].omi_mask_label", true);
    invalid(
        &body[..17],
        "pictures[0].masks[0].omi_mask_confidence",
        true,
    );
    for n in [255, 256] {
        let mut changed = body[..18].to_vec();
        changed.resize(18 + n, b'x');
        changed.extend(&body[21..]);
        if n == 255 {
            let values = valid(Prefix, &frame(&changed)).0;
            let parsed = info(&values);
            let VvcObjectMasks::Explicit(masks) = &parsed.pictures[0].as_ref().unwrap().masks
            else {
                panic!()
            };
            assert_eq!(masks[0].omi_mask_label.as_ref().unwrap().len(), 255);
        } else {
            invalid(&changed, "pictures[0].masks[0].omi_mask_label", false);
        }
    }
}

#[test]
fn object_mask_prefixes_cannot_split_a_label_or_a_language_tag() {
    let body = wire_codec::ebsp::unescape_ebsp_to_rbsp(&FULL[2..FULL.len() - 1]);
    for (bits, expected) in [
        (1, true),
        (3, false),
        (24, true),
        (32, false),
        (40, false),
        (47, false),
        (48, true),
        (144, true),
        (145, false),
        (168, false),
        (176, true),
        (200, true),
        (203, false),
        (208, true),
        (211, true),
        (212, false),
    ] {
        let n = u8::div_ceil(bits, 8);
        let mut raw = vec![201, 5 + n, 0, 217, 0, 0, bits - 1];
        raw.extend(&body[..usize::from(n)]);
        if !bits.is_multiple_of(8) {
            *raw.last_mut().unwrap() |= u8::MAX >> (bits % 8);
        }
        raw.push(0x80);
        let values = inspect(Prefix, &rbsp_vec_to_ebsp_bytes(raw))
            .parsed
            .unwrap();
        assert_eq!(
            matches!(codec(&values, 0), VvcSeiPayload::PrefixIndication(_)),
            expected,
            "{bits}"
        );
    }
}

#[test]
fn object_mask_declarations_keep_association_order_and_omitted_bounds() {
    // Primary layers 7, 2. Auxiliary 19 maps to 7 twice and auxiliary 9
    // to 2 then 7. Eq. (110) iterates associations, not a set of layer IDs.
    let mut b = MsbBitWriter::new();
    b.write_bits(8, 13).unwrap();
    for id in [7, 2, 19, 9] {
        b.write_bits(6, id).unwrap();
        b.write_bits(8, if id > 7 { 3 } else { 0 }).unwrap();
        if id > 7 {
            b.write_bits(6, 1).unwrap();
            b.write_bits(6, u64::from(id == 9)).unwrap();
            b.write_bits(6, 0).unwrap();
        }
    }
    let sdi = finish(b);
    let body = wire_codec::ebsp::unescape_ebsp_to_rbsp(&FULL[..FULL.len() - 1]);
    for n in [0, MAX_SEI_MESSAGES] {
        let mut raw = [42, 1, 0x59].repeat(n);
        raw.extend([208, sdi.len() as u8]);
        raw.extend(&sdi);
        raw.extend([133, 30, 0x30]);
        raw.extend(&*body);
        raw.push(0x80);
        let values = plain(Prefix, &rbsp_vec_to_ebsp_bytes(raw)).unwrap();
        let mut declarations = values.declarations();
        let VvcSeiDeclaration::ScalabilityDimensionInfo(info) = declarations.next().unwrap().2
        else {
            panic!()
        };
        assert!(info.object_mask_layers(7).eq([19, 19, 9]));
        assert!(info.object_mask_layers(2).eq([9]));
        assert_eq!(info.object_mask_layers(0).count(), 0);
        let (header, offset, entry) = declarations.next().unwrap();
        assert_eq!(offset, (n * 3 + 2 + sdi.len() + 5) as u32);
        assert_eq!(entry.auxiliary_layers(2), Some(u64::MAX << 2));
        let VvcSeiDeclaration::ObjectMaskInfo {
            update: Some(summary),
            ..
        } = entry
        else {
            panic!()
        };
        assert_eq!(summary.pictures[0].unwrap().max_sample, 3);
        assert!(summary.persistence && summary.pictures[0].unwrap().has_continuation);
        let local = values.object_mask_at(header, offset).unwrap();
        if n == 0 {
            assert!(matches!(local, crate::VvcObjectMaskRef::Detail(_)));
        } else {
            assert_eq!(local, crate::VvcObjectMaskRef::Summary(&summary));
        }
        assert!(values.object_mask_at(header, offset + 1).is_none());
        assert_eq!(summary.pictures[1], None);
        assert_eq!(summary.pictures[2], Some(VvcObjectMaskBounds::default()));
        assert_eq!((summary.id_bits, summary.sample_bits), (2, 8));
        assert_eq!(
            (summary.confidence_bits, summary.depth_bits),
            (Some(3), Some(4))
        );
        assert!(declarations.next().is_none());
    }
}

#[test]
fn object_mask_targets_are_bounded_across_nested_and_omitted_messages() {
    let mut b = head(1023, 0, 0);
    b.write_bits(4, 0).unwrap();
    for _ in 0..1024 {
        b.write_bit(false);
    }
    let payload = finish(b);
    let mut msg = vec![133, payload.len() as u8 + 3, 0x30, 217, payload.len() as u8];
    msg.extend(payload);
    let n = VvcSeiMessages::MAX_LAYER_TARGETS / 1024;
    let mut raw = msg.repeat(n);
    raw.push(0x80);
    let values = plain(Prefix, &rbsp_vec_to_ebsp_bytes(raw.clone())).unwrap();
    assert!(values.omitted_messages > 0);
    assert_eq!(values.declarations().count(), n);
    raw.splice(0..0, msg);
    assert!(plain(Prefix, &rbsp_vec_to_ebsp_bytes(raw)).is_err());
}

fn finish(mut b: MsbBitWriter) -> Vec<u8> {
    if !b.is_byte_aligned() {
        b.write_bit(true);
    }
    b.into_vec()
}

fn head(pictures: u64, id: u64, sample: u64) -> MsbBitWriter {
    let mut b = MsbBitWriter::new();
    b.write_bits(2, 0).unwrap();
    b.write_ue(pictures).unwrap();
    b.write_ue(id).unwrap();
    b.write_ue(sample).unwrap();
    b
}

fn masks(n: u64, tolerance: u32, labelled: bool) -> MsbBitWriter {
    let mut b = head(0, 15, 24);
    b.write_bits(4, if labelled { 9 } else { 8 }).unwrap();
    if labelled {
        b.write_bit(false);
    }
    b.write_bit(true);
    b.write_ue(n).unwrap();
    if n != 0 {
        b.write_bits(32, tolerance.into()).unwrap();
    }
    b
}

fn mask(b: &mut MsbBitWriter, id: u16, sample: u32) {
    b.write_bits(16, id.into()).unwrap();
    b.write_bit(true);
    b.write_bits(32, sample.into()).unwrap();
    b.write_bit(false);
}

#[test]
fn object_mask_code_limits_do_not_depend_on_retention_or_alignment() {
    invalid(
        &finish(head(1024, 0, 0)),
        "omi_num_aux_pic_layer_minus1",
        false,
    );
    invalid(&finish(head(0, 16, 0)), "omi_mask_id_length_minus1", false);
    invalid(
        &finish(head(0, 0, 25)),
        "omi_mask_sample_value_length_minus8",
        false,
    );
    invalid(
        &finish(masks(65537, 0, false)),
        "pictures[0].omi_num_masks_in_pic",
        false,
    );
    for tolerance in [0x7fff_ffff, 0x8000_0000, u32::MAX] {
        let mut b = masks(2, tolerance, false);
        mask(&mut b, u16::MAX, 0);
        mask(&mut b, 0, u32::MAX);
        let body = finish(b);
        if tolerance == 0x7fff_ffff {
            let (values, tree) = valid(Prefix, &frame(&body));
            let parsed = info(&values);
            let pic = parsed.pictures[0].as_ref().unwrap();
            assert_eq!(pic.masks.bounds().max_sample, u32::MAX);
            assert_eq!(pic.omi_aux_sample_tolerance, Some(tolerance));
            assert_eq!(parsed.omi_mask_label_language, VvcObjectMaskLabels::Absent);
            assert_eq!(parsed.mask_id(0, 0), Some(65535));
            assert!(tree.find_by_path("omi_bit_equal_to_zero_b").is_none());
        } else {
            invalid(&body, "pictures[0].masks[1].omi_aux_sample_value", false);
        }
    }

    // No label alignment between records. Exactly 2^16 IDs are legal.
    let mut b = masks(65536, 0, false);
    for id in 0..=u16::MAX {
        mask(&mut b, id, id.into());
    }
    let values = plain(Prefix, &frame(&finish(b))).unwrap();
    let parsed = info(&values);
    assert_eq!(parsed.mask_id(0, 0), None);
    assert_eq!(
        parsed.pictures[0].as_ref().unwrap().masks,
        VvcObjectMasks::Omitted(VvcObjectMaskBounds {
            has_continuation: false,
            count: 65536,
            max_sample: 65535,
            right: 0,
            bottom: 0
        })
    );
    assert!(values.retained_heap_bytes() < 4096);
    assert!(matches!(
        codec(&values, 1),
        VvcSeiPayload::AlternativeTransfer(_)
    ));
}

#[test]
fn object_mask_detail_limit_still_checks_the_last_label_and_its_terminator() {
    // The labels alone exceed 512 KiB before the final mask.
    let mut b = masks(2060, 0, true);
    for i in 0..2060 {
        mask(&mut b, i, i.into());
        while !b.is_byte_aligned() {
            b.write_bit(false);
        }
        if i < 2059 {
            b.write_bytes(&[b'a'; 255]).unwrap();
            b.write_bits(8, 0).unwrap();
        }
    }
    let mut body = b.into_vec();
    let start = body.len();
    for (ending, expected) in [
        (&[0][..], None),
        (&[0xff, 0], Some(false)),
        (b"q", Some(true)),
        (&[b'q'; 256], Some(false)),
    ] {
        body.truncate(start);
        body.extend(ending);
        let values = plain(Prefix, &frame(&body)).unwrap();
        match expected {
            None => {
                let parsed = info(&values);
                assert_eq!(
                    parsed.omi_mask_label_language,
                    VvcObjectMaskLabels::UnspecifiedLanguage
                );
                let VvcObjectMasks::Omitted(bounds) = parsed.pictures[0].as_ref().unwrap().masks
                else {
                    panic!()
                };
                assert_eq!((bounds.count, bounds.max_sample), (2060, 2059));
                assert!(values.retained_heap_bytes() < 4096);
            }
            Some(truncated) => {
                let VvcSeiPayload::Invalid(issue) = codec(&values, 0) else {
                    panic!()
                };
                assert_eq!(matches!(issue, VvcSeiIssue::Truncated), truncated);
            }
        }
        assert!(matches!(
            codec(&values, 1),
            VvcSeiPayload::AlternativeTransfer(_)
        ));
    }
}
