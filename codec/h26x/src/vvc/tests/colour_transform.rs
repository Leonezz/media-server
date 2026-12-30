use super::*;
use wire_codec::{BitWrite, MsbBitWriter};

// VTM 24.0 --SEICTIEnabled=1, 10-bit, with and without explicit
// signal info. Original prefix payloads including EPBs and trailing bits.
const INDEPENDENT: &[u8] = &[
    142, 25, 12, 24, 72, 128, 73, 16, 0, 0, 3, 0, 8, 3, 255, 0, 64, 32, 12, 4, 1, 65, 16, 132, 65,
    32, 80, 24, 128,
];
const SHARED: &[u8] = &[
    142, 15, 130, 48, 0, 0, 3, 0, 8, 3, 254, 0, 64, 48, 28, 15, 7, 224, 128,
];
const INFERRED: &[u8] = &[142, 12, 0, 64, 32, 142, 0, 0, 3, 0, 2, 0, 255, 255, 48, 128];

fn value(messages: &VvcSeiMessages) -> VvcColourTransformInfo {
    let VvcSeiPayload::ColourTransformInfo(v) = codec(messages, 0) else {
        panic!("missing transform")
    };
    v
}

#[test]
fn vtm_remapped_signal_and_tables_have_original_coordinates() {
    let (sei, tree) = valid(Prefix, INDEPENDENT);
    let c = value(&sei);
    assert_eq!(c.colour_transform_id, 23);
    assert!(!c.ignored());
    assert_eq!(sei.messages[0].interpreted_bits, 196);
    assert!(sei.has_vcl_associated());
    let t = c.transform.unwrap();
    assert!(!t.colour_transform_persistence_flag);
    assert_eq!(t.colour_transform_bit_depth_minus8, 2);
    assert_eq!(t.colour_transform_log2_number_of_points_per_lut_minus1, 1);
    let signal = t.signal.unwrap();
    assert!(signal.colour_transform_full_range_flag);
    assert_eq!(signal.colour_transform_primaries.as_u8(), 9);
    assert_eq!(signal.colour_transform_transfer_function.as_u8(), 16);
    assert_eq!(signal.colour_transform_matrix_coefficients.as_u8(), 9);
    assert_eq!(t.colour_transform_cross_comp_inferred_flag, None);
    assert_eq!(t.component_table(0).unwrap(), [0, 0, 0, 256, 511]);
    assert_eq!(t.component_table(1).unwrap(), [1, 2, 3, 4, 5]);
    assert_eq!(t.component_table(2).unwrap(), [17, 33, 65, 129, 257]);
    assert_eq!(t.component_table(3), None);
    assert_eq!(t.colour_transform_chroma_offset, None);
    let point = node(&tree, "lut[0].point[1].colour_transf_lut");
    assert_eq!(point.span.start, BitPos::new(8, 7));
    assert_eq!(point.span.end, BitPos::new(11, 1));
    assert_eq!(tree.ebsp_escapes, [10]);
    assert_eq!(tree.node_at_bit(point.span.start), BitHit::Node(point.id));
    let point = node(&tree, "lut[2].point[4].colour_transf_lut");
    assert_eq!(point.span.start, BitPos::new(26, 2));
    assert_eq!(tree.node_at_bit(point.span.start), BitHit::Node(point.id));
    let (suffix, _) = valid(Suffix, INDEPENDENT);
    assert!(!matches!(suffix.messages[0].data, SeiData::Codec(_)));
}

#[test]
fn vtm_explicit_shared_and_inferred_chroma_remain_distinct() {
    for (raw, id, inferred, count) in [(SHARED, 0, false, 2), (INFERRED, 512, true, 1)] {
        let (sei, tree) = valid(Prefix, raw);
        let c = value(&sei);
        assert_eq!(c.colour_transform_id, id);
        let t = c.transform.unwrap();
        assert_eq!(t.signal, None);
        assert_eq!(t.colour_transform_cross_comp_inferred_flag, Some(inferred));
        assert_eq!(t.colour_transf_lut.len(), count);
        assert_eq!(t.component_table(0).unwrap(), [0, 0, 0, 256, 511]);
        assert_eq!(t.component_table(2), t.component_table(1));
        assert_eq!(t.colour_transform_chroma_offset, inferred.then_some(1017));
        assert_eq!(
            tree.find_by_path("colour_transform_lut2_present_flag")
                .is_some(),
            !inferred
        );
        if inferred {
            assert_eq!(t.component_table(1), None);
        } else {
            assert_eq!(t.component_table(1).unwrap(), [1, 3, 7, 15, 31]);
        }
    }
}

fn finish(mut b: MsbBitWriter) -> Vec<u8> {
    if !b.is_byte_aligned() {
        b.write_rbsp_trailing_bits();
    }
    b.into_vec()
}

#[test]
fn every_id_has_a_retained_code_including_cancel_and_reserved_purposes() {
    for (id, ignored) in [
        (0, false),
        (255, false),
        (256, true),
        (511, true),
        (512, false),
        (0x7fff_ffff, false),
        (0x8000_0000, true),
        (u32::MAX - 1, true),
    ] {
        let mut b = MsbBitWriter::new();
        b.write_ue(u64::from(id)).unwrap();
        b.write_bit(true);
        let c = value(&valid(Prefix, &frame_then_transfer(142, &finish(b))).0);
        assert_eq!(c.colour_transform_id, id);
        assert_eq!(c.transform, None);
        assert_eq!(c.ignored(), ignored);
    }
    let mut b = MsbBitWriter::new();
    b.write_ue(u64::from(u32::MAX)).unwrap();
    malformed_field(142, &finish(b), "colour_transform_id", false);
}

fn message(depth: u8, log2: u8, cross: Option<bool>, signal: Option<[u8; 3]>) -> Vec<u8> {
    let mut b = MsbBitWriter::new();
    b.write_ue(513).unwrap();
    b.write_bit(false);
    b.write_bit(true);
    b.write_bit(signal.is_some());
    if let Some(values) = signal {
        b.write_bit(false);
        b.write_bytes(&values).unwrap();
    }
    b.write_bits(4, u64::from(depth - 8)).unwrap();
    b.write_bits(3, u64::from(log2 - 1)).unwrap();
    b.write_bit(cross.is_some());
    if let Some(infer) = cross {
        b.write_bit(infer);
    }
    let width = u32::from(2 + depth - log2);
    let row = |b: &mut MsbBitWriter| {
        for i in 0..=(1u32 << log2) {
            b.write_bits(width, if i % 2 == 0 { (1u64 << width) - 1 } else { 0 })
                .unwrap();
        }
    };
    row(&mut b);
    if cross == Some(true) {
        b.write_bits(width, (1u64 << width) - 1).unwrap();
    } else {
        b.write_bit(true);
        row(&mut b);
        row(&mut b);
    }
    finish(b)
}

#[test]
fn variable_widths_include_both_endpoints_and_allow_ignored_depths() {
    for depth in [8, 16, 17, 23] {
        for log2 in [1, 8] {
            for cross in [None, Some(true), Some(false)] {
                let data = message(depth, log2, cross, None);
                let (m, tree) = valid(Prefix, &frame_then_transfer(142, &data));
                assert!(matches!(
                    codec(&m, 1),
                    VvcSeiPayload::AlternativeTransfer(_)
                ));
                let c = value(&m);
                assert_eq!(c.ignored(), depth > 16);
                let v = c.transform.unwrap();
                assert!(v.colour_transform_persistence_flag);
                assert_eq!(v.colour_transform_cross_comp_inferred_flag, cross);
                let peak = (1u32 << (2 + depth - log2)) - 1;
                for row in &v.colour_transf_lut {
                    assert_eq!(row.len(), (1usize << log2) + 1);
                    assert_eq!(row[0], peak);
                    assert_eq!(row[1], 0);
                    assert_eq!(row.last(), Some(&peak));
                }
                assert_eq!(
                    v.colour_transform_chroma_offset,
                    (cross == Some(true)).then_some(peak)
                );
                let item = node(&tree, "lut[0].point[2].colour_transf_lut");
                assert_eq!(item.span.effective_bits, u32::from(2 + depth - log2));
            }
        }
    }
}

#[test]
fn a_bad_colour_code_or_short_lut_stops_at_its_own_field() {
    for (i, bad, path) in [
        (0, 0, "colour_transform_primaries"),
        (1, 3, "colour_transform_transfer_function"),
        (2, 3, "colour_transform_matrix_coefficients"),
    ] {
        let mut signal = [1; 3];
        signal[i] = bad;
        malformed_field(142, &message(10, 2, None, Some(signal)), path, false);
    }
    let allowed = message(10, 2, None, Some([251, 252, 253]));
    let c = value(&valid(Prefix, &frame_then_transfer(142, &allowed)).0);
    let signal = c.transform.unwrap().signal.unwrap();
    assert_eq!(signal.colour_transform_primaries.as_u8(), 251);
    assert_eq!(signal.colour_transform_transfer_function.as_u8(), 252);
    assert_eq!(signal.colour_transform_matrix_coefficients.as_u8(), 253);
    let raw = |bytes: &[u8]| {
        wire_codec::ebsp::unescape_ebsp_to_rbsp(&bytes[2..bytes.len() - 1]).into_owned()
    };
    let body = raw(INDEPENDENT);
    malformed_field(142, &body[..24], "lut[2].point[4].colour_transf_lut", true);
    malformed_field(
        142,
        &raw(INFERRED)[..11],
        "colour_transform_chroma_offset",
        true,
    );
    let c = value(&valid(Prefix, INDEPENDENT).0);
    let (m, _) = valid(Prefix, &[&[133, 28, 0x30][..], INDEPENDENT].concat());
    let VvcSeiPayload::ScalableNesting(sn) = codec(&m, 0) else {
        panic!()
    };
    assert_eq!(value(&sn.nested), c);
    for (bits, ok) in [
        (8, false),
        (9, true),
        (10, true),
        (13, true),
        (14, false),
        (21, true),
        (45, true),
        (46, false),
        (55, true),
        (94, false),
        (95, true),
        (96, true),
        (195, false),
        (196, true),
    ] {
        check_prefix(142, &body, bits, ok);
    }
}

#[test]
fn explicit_tables_count_against_the_shared_nal_budget() {
    let body = message(16, 8, Some(false), None);
    let mut record = vec![142];
    record.resize(1 + body.len() / 255, 255);
    record.push((body.len() % 255) as u8);
    let header_bytes = record.len();
    record.extend(body);
    let charge = 2 * size_of::<usize>()
        + size_of::<crate::VvcColourTransform>()
        + 3 * (size_of::<Box<[u32]>>() + 257 * size_of::<u32>());
    let n = MAX_SEI_DETAIL_HEAP_BYTES / charge;
    let mut raw = record.repeat(n + 1);
    raw.push(0x80);
    let m = plain(Prefix, &rbsp_vec_to_ebsp_bytes(raw)).unwrap();
    assert_eq!((m.messages.len(), m.omitted_messages), (n, 1));
    assert_eq!(detail_bytes(&m.messages[0].data), charge);
    assert!(m.retained_heap_bytes() >= buffer_bytes(&m.messages) + n * charge);
    let (header, offset, ..) = m.layer_payloads(0).last().unwrap();
    assert_eq!(header.kind, VvcColourTransformInfo::PAYLOAD_TYPE);
    assert_eq!(offset as usize, n * record.len() + header_bytes);
    assert_eq!(
        m.colour_transform_at(offset),
        Some((513, VvcDisplayUpdate::Signalled(true)))
    );
}

#[test]
fn nested_and_omitted_transforms_preserve_updates_but_not_invalid_or_reserved_codes() {
    let mut raw = [42, 1, 0x55].repeat(MAX_SEI_MESSAGES);
    let base = raw.len() as u32;
    raw.extend([133, 4, 0x30, 142, 1, 0xe0]);
    raw.extend([142, 1, 0x00]); // truncated ID
    let reserved = message(17, 1, None, None);
    raw.extend([142, reserved.len() as u8]);
    raw.extend(reserved);
    raw.push(0x80);
    let m = plain(Prefix, &rbsp_vec_to_ebsp_bytes(raw)).unwrap();
    let offsets = m
        .layer_payloads(1)
        .map(|(_, o, mask, _)| (o, mask))
        .collect::<Vec<_>>();
    assert_eq!(
        offsets,
        [(base + 5, u64::MAX << 1), (base + 8, 2), (base + 11, 2)]
    );
    assert_eq!(
        m.colour_transform_at(base + 5),
        Some((0, VvcDisplayUpdate::Cancelled))
    );
    for offset in [base + 8, base + 11] {
        assert_eq!(m.colour_transform_at(offset), None);
    }
    assert_eq!(plain(Suffix, SHARED).unwrap().colour_transform_at(2), None);
}
