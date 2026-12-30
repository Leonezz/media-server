use super::*;
use crate::{
    VvcFilmGrainBlending, VvcFilmGrainExtension, VvcFilmGrainInterval, VvcFilmGrainModel,
    VvcFilmGrainSignal, VvcFilmGrainSize,
};
use wire_codec::{BitWrite, MsbBitWriter, cicp::CicpMatrixCoefficientsV4};

// Prefix SEI EBSP from a VTM 24.0 64x64 Main 10 encode. EncoderApp
// specified overlapping Y intervals and Cb model value 512. DecoderApp
// --OutputDecodedSEIMessagesFilename reports the same 28-byte payload.
const VTM: &[u8] = &[
    19, 28, 1, 56, 13, 0, 127, 6, 1, 1, 196, 53, 67, 252, 16, 5, 2, 66, 136, 128, 0, 0, 3, 0, 1, 0,
    0, 3, 1, 231, 208, 99, 128,
];

fn info(sei: &VvcSeiMessages) -> VvcFilmGrainCharacteristics {
    let VvcSeiPayload::FilmGrainCharacteristics(Some(v)) = codec(sei, 0) else {
        panic!("missing FGC")
    };
    v
}

#[test]
fn vtm_grain_keeps_the_transmitted_rows_and_physical_escape_positions() {
    let (sei, tree) = valid(Prefix, VTM);
    assert_eq!(sei.messages[0].interpreted_bits, 223);
    assert!(sei.has_vcl_associated());
    let (header, offset, ..) = sei.layer_payloads(0).next().unwrap();
    assert_eq!(
        sei.film_grain_at(header, offset),
        Some(VvcFilmGrainSignal::Model {
            persistent: true,
            input_depths: Some([Some(8), Some(10), Some(8)]),
        })
    );
    let v = info(&sei);
    assert_eq!(v.fg_model_id, VvcFilmGrainModel::FrequencyFiltering);
    assert_eq!(v.fg_blending_mode_id, VvcFilmGrainBlending::Additive);
    assert_eq!(v.fg_log2_scale_factor, 4);
    assert!(v.colour.is_none());
    assert!(v.fg_characteristics_persistence_flag);
    assert_eq!(v.extension, None);
    let [Some(y), Some(cb), Some(cr)] = &v.components else {
        panic!()
    };
    assert_eq!(y.intervals[0].fg_intensity_interval_upper_bound, 127);
    assert_eq!(y.intervals[1].fg_intensity_interval_lower_bound, 80);
    assert_eq!(y.model_values(0).unwrap(), [24, 8, 7, 2, 3, 0]);
    assert_eq!(y.model_values(1).unwrap(), [16, 10, 9, 5, 2, 1]);
    assert_eq!(cb.model_values(0).unwrap(), [512]);
    assert_eq!(cr.model_values(0).unwrap(), [12]);
    assert_eq!(v.effective_model_values(1, 0), Some([512, 8, 8, 0, 0, 0]));
    assert_eq!(v.effective_model_values(2, 1), None);
    assert_eq!(v.effective_model_values(3, 0), None);
    assert_eq!(
        sei.retained_heap_bytes(),
        buffer_bytes(&sei.messages) + 4 * size_of::<VvcFilmGrainInterval>()
    );
    assert_eq!(tree.ebsp_escapes, [22, 27]);
    assert_eq!(
        node(&tree, "payload_type").meaning.as_deref(),
        Some("film_grain_characteristics")
    );
    for (path, byte, bit, n, val) in [
        ("fg_model_id", 2, 1, 2, SyntaxValue::UInt(0)),
        (
            "presence[2].fg_comp_model_present_flag",
            3,
            4,
            1,
            SyntaxValue::Bool(true),
        ),
        (
            "component[0].interval[1].value[5].fg_comp_model_value",
            18,
            7,
            3,
            SyntaxValue::Int(1),
        ),
        (
            "component[1].interval[0].fg_intensity_interval_upper_bound",
            21,
            5,
            8,
            SyntaxValue::UInt(0),
        ),
        (
            "component[1].interval[0].value[0].fg_comp_model_value",
            23,
            5,
            21,
            SyntaxValue::Int(512),
        ),
        (
            "component[2].fg_num_intensity_intervals_minus1",
            26,
            2,
            8,
            SyntaxValue::UInt(0),
        ),
        (
            "fg_characteristics_persistence_flag",
            31,
            6,
            1,
            SyntaxValue::Bool(true),
        ),
    ] {
        let item = node(&tree, &format!("film_grain_characteristics.{path}"));
        assert_eq!(item.span.start, BitPos::new(byte, bit), "{path}");
        assert_eq!(item.span.effective_bits, n, "{path}");
        assert_eq!(item.value, val, "{path}");
        assert_eq!(tree.node_at_bit(item.span.start), BitHit::Node(item.id));
        assert!(
            item.semantics()
                .refs()
                .any(|r| r.spec == &media_standards::H274_V4 && r.clause == Some("8.5.1"))
        );
    }
    for (byte, path) in [
        (
            22,
            "component[1].interval[0].fg_intensity_interval_upper_bound",
        ),
        (27, "component[2].fg_num_intensity_intervals_minus1"),
    ] {
        assert_eq!(
            tree.node_at_bit(BitPos::new(byte, 0)),
            BitHit::EmulationPreventionByte {
                byte,
                enclosing_node: Some(node(&tree, path).id)
            }
        );
    }
    assert!(
        tree.find_by_path("fg_spatial_resolution_present_flag")
            .is_none()
    );
}

#[test]
fn dispatch_and_prefixes_distinguish_cancel_reserved_suffix_and_partial_coefficients() {
    let (cancel, tree) = valid(Prefix, &[19, 1, 0xc0, 0x80]);
    assert!(matches!(
        codec(&cancel, 0),
        VvcSeiPayload::FilmGrainCharacteristics(None)
    ));
    assert!(tree.find_by_path("fg_model_id").is_none());
    let (suffix, tree) = valid(Suffix, VTM);
    assert!(matches!(suffix.messages[0].data, SeiData::Opaque));
    let (header, offset, ..) = suffix.layer_payloads(0).next().unwrap();
    assert_eq!(suffix.film_grain_at(header, offset), None);
    assert_eq!(
        node(&tree, "payload_type").meaning.as_deref(),
        Some("reserved_message")
    );
    let (nested, _) = valid(Prefix, &[&[133, 31, 0x30], VTM].concat());
    let VvcSeiPayload::ScalableNesting(sn) = codec(&nested, 0) else {
        panic!()
    };
    assert_eq!(info(&sn.nested), info(&plain(Prefix, VTM).unwrap()));
    let body = wire_codec::ebsp::unescape_ebsp_to_rbsp(&VTM[2..VTM.len() - 1]);
    for (bits, ok) in [
        (1, true),
        (2, false),
        (3, true),
        (4, true),
        (12, true),
        (13, true),
        (14, false),
        (21, true),
        (23, false),
        (24, true),
        (40, true),
        (41, false),
        (50, false),
        (51, true),
        (138, true),
        (165, true),
        (185, false),
        (186, true),
        (223, true),
        (224, true),
    ] {
        check_prefix(19, &body, bits, ok);
    }
    malformed_field(
        19,
        &body[..21],
        "component[1].interval[0].value[0].fg_comp_model_value",
        true,
    );
    malformed_field(
        19,
        &body[..24],
        "component[2].fg_num_intensity_intervals_minus1",
        true,
    );
}

// One interval on each indicated component. Explicit descriptions can
// vary both component depths independently of the active SPS.
fn model(model: u8, blending: u8, colour: Option<[u8; 5]>, values: [&[i64]; 3]) -> MsbBitWriter {
    let mut b = MsbBitWriter::new();
    b.write_bits(3, u64::from(model)).unwrap();
    b.write_bit(colour.is_some());
    if let Some([y, c, p, t, m]) = colour {
        b.write_bits(3, u64::from(y)).unwrap();
        b.write_bits(3, u64::from(c)).unwrap();
        b.write_bit(true);
        b.write_bytes(&[p, t, m]).unwrap();
    }
    b.write_bits(2, u64::from(blending)).unwrap();
    b.write_bits(4, 15).unwrap();
    for row in values {
        b.write_bit(!row.is_empty());
    }
    for row in values.into_iter().filter(|row| !row.is_empty()) {
        b.write_bits(11, row.len() as u64 - 1).unwrap();
        b.write_bytes(&[0, 255]).unwrap();
        for &v in row {
            b.write_se(v).unwrap();
        }
    }
    b.write_bit(false);
    b
}

fn finish(mut b: MsbBitWriter) -> Vec<u8> {
    if !b.is_byte_aligned() {
        b.write_rbsp_trailing_bits();
    }
    b.into_vec()
}

fn parse(b: MsbBitWriter) -> VvcFilmGrainCharacteristics {
    info(&valid(Prefix, &frame_then_transfer(19, &finish(b))).0)
}

#[test]
fn each_model_uses_the_component_depth_and_its_own_cutoff_and_inference_rules() {
    let colour = Some([0, 1, 9, 16, 8]);
    let y = &[-128, 127, -1, 2, -8, 5];
    let v = parse(model(1, 1, colour, [y, &[-256], &[255]]));
    assert_eq!(v.fg_model_id, VvcFilmGrainModel::AutoRegression);
    assert_eq!(v.fg_blending_mode_id, VvcFilmGrainBlending::Multiplicative);
    assert_eq!(
        v.colour.unwrap().fg_matrix_coeffs,
        CicpMatrixCoefficientsV4::YCgCo
    );
    assert_eq!(
        v.effective_model_values(0, 0),
        Some([-128, 127, -1, 2, -8, 5])
    );
    assert_eq!(v.effective_model_values(1, 0), Some([-256, 0, 0, 0, 1, 0]));
    let v = parse(model(
        0,
        0,
        colour,
        [&[255, 15], &[511, 0, 15, 0, 15, 511], &[]],
    ));
    assert_eq!(v.effective_model_values(0, 0), Some([255, 15, 15, 0, 0, 0]));
    assert!(v.components[2].is_none());
    for (m, i, row) in [
        (0, 0, &[-1][..]),
        (0, 0, &[256]),
        (0, 1, &[1, 16]),
        (0, 2, &[1, 0, 16]),
        (0, 3, &[1, 2, 3, 3]),
        (0, 4, &[1, 2, 3, 2, 4]),
        (0, 5, &[1, 2, 3, 2, 3, 256]),
        (1, 0, &[-129]),
        (1, 0, &[128]),
    ] {
        malformed_field(
            19,
            &finish(model(m, 0, colour, [row, &[], &[]])),
            &format!("value[{i}].fg_comp_model_value"),
            false,
        );
    }
    for m in [0, 1] {
        malformed_field(
            19,
            &finish(model(m, 0, colour, [&[0; 7], &[], &[]])),
            "fg_num_model_values_minus1",
            false,
        );
    }
    malformed_field(
        19,
        &finish(model(1, 0, colour, [&[], &[], &[256]])),
        "component[2].interval[0].value[0].fg_comp_model_value",
        false,
    );
}

#[test]
fn model_colour_is_independent_and_reserved_signalling_cannot_cancel_history() {
    for m in [0, 16, 17] {
        let v = parse(model(
            1,
            0,
            Some([7, 7, 1, 1, m]),
            [&[-16384, 16383], &[], &[]],
        ));
        assert_eq!(v.colour.unwrap().fg_matrix_coeffs.as_u8(), m);
        malformed_field(
            19,
            &finish(model(0, 0, Some([0, 1, 1, 1, m]), [&[]; 3])),
            "fg_matrix_coeffs",
            false,
        );
    }
    for (c, path) in [
        ([0, 2, 1, 1, 8], "fg_matrix_coeffs"),
        ([1, 0, 1, 1, 8], "fg_matrix_coeffs"),
        ([1, 1, 0, 1, 1], "fg_colour_primaries"),
        ([1, 1, 1, 3, 1], "fg_transfer_characteristics"),
        ([1, 1, 1, 1, 3], "fg_matrix_coeffs"),
    ] {
        malformed_field(19, &finish(model(0, 0, Some(c), [&[]; 3])), path, false);
    }
    let v = parse(model(0, 0, Some([0, 1, 255, 255, 255]), [&[]; 3]));
    assert!(matches!(
        v.colour.unwrap().fg_matrix_coeffs,
        CicpMatrixCoefficientsV4::FutureReserved(_)
    ));
    assert!(!v.ignored());
    for code in [2, 3] {
        let v = parse(model(code, 0, None, [&[1], &[], &[]]));
        assert_eq!(v.fg_model_id, VvcFilmGrainModel::Reserved(code));
        assert!(v.ignored());
        assert!(v.effective_model_values(0, 0).is_none());
        let v = parse(model(0, code, None, [&[1], &[], &[]]));
        assert_eq!(v.fg_blending_mode_id, VvcFilmGrainBlending::Reserved(code));
        assert!(v.ignored());
    }
}

fn extension(size: Option<(u64, u64)>) -> Vec<u8> {
    let mut b = model(0, 0, Some([0, 0, 1, 1, 1]), [&[]; 3]);
    b.write_bit(size.is_some());
    if let Some((w, h)) = size {
        b.write_ue(w).unwrap();
        b.write_ue(h).unwrap();
    }
    b.write_rbsp_trailing_bits();
    b.into_vec()
}

#[test]
fn extension_presence_uses_the_bounded_payload_and_requires_the_alignment_marker() {
    let b = extension(None);
    let (sei, tree) = valid(Prefix, &frame_then_transfer(19, &b));
    assert_eq!(
        info(&sei).extension,
        Some(VvcFilmGrainExtension { resolution: None })
    );
    assert_eq!(
        node(&tree, "fg_spatial_resolution_present_flag").value,
        SyntaxValue::Bool(false)
    );
    assert_eq!(sei.messages[0].interpreted_bits, 46);
    let v = extension(Some((1, 7)));
    for (n, ok) in [
        (45, true),
        (46, true),
        (47, false),
        (49, true),
        (55, false),
        (56, true),
        (57, false),
    ] {
        check_prefix(19, &v, n, ok);
    }
    // The height ends at a byte boundary. The next message is not a marker.
    assert_eq!(v.len(), 8);
    malformed_field(19, &v[..7], "payload_bit_equal_to_one", true);
    for (w, h) in [(1, 65536), (65536, 1), (0, 1), (1, 0)] {
        let (sei, tree) = valid(Prefix, &frame_then_transfer(19, &extension(Some((w, h)))));
        let v = info(&sei);
        assert_eq!(
            v.extension.unwrap().resolution,
            Some(VvcFilmGrainSize {
                fg_pic_width_in_luma_samples: w as u32,
                fg_pic_height_in_luma_samples: h as u32
            })
        );
        assert_eq!(v.ignored(), w == 0 || h == 0);
        assert!(matches!(
            codec(&sei, 1),
            VvcSeiPayload::AlternativeTransfer(_)
        ));
        assert_eq!(
            node(&tree, "fg_pic_height_in_luma_samples").value,
            SyntaxValue::UInt(h)
        );
    }
    for (size, field) in [
        ((65537, 1), "fg_pic_width_in_luma_samples"),
        ((1, 65537), "fg_pic_height_in_luma_samples"),
    ] {
        malformed_field(19, &extension(Some(size)), field, false);
    }
}

#[test]
fn late_nested_signals_keep_depth_requirements_and_distinguish_ignored_from_cancel() {
    use VvcFilmGrainSignal::{Cancelled, Ignored, Model};
    let samples = [
        (
            finish(model(1, 0, None, [&[-128, 128], &[-32768], &[0]])),
            Model {
                persistent: false,
                input_depths: Some([Some(9), Some(16), Some(8)]),
            },
        ),
        (
            finish(model(0, 0, Some([4, 4, 1, 1, 1]), [&[], &[1024], &[]])),
            Model {
                persistent: false,
                input_depths: None,
            },
        ),
        (finish(model(2, 0, None, [&[]; 3])), Ignored),
        (finish(model(0, 3, None, [&[]; 3])), Ignored),
        (extension(Some((1, 0))), Ignored),
        (vec![0xc0], Cancelled),
    ];
    for count in [0, 4096] {
        let mut raw = [42, 1, 0x59].repeat(count);
        for (body, _) in &samples {
            raw.extend([133, 3 + body.len() as u8, 0x30, 19, body.len() as u8]);
            raw.extend(body);
        }
        raw.push(0x80);
        let ebsp = rbsp_vec_to_ebsp_bytes(raw);
        let messages = plain(Prefix, &ebsp).unwrap();
        assert_eq!(messages, inspect(Prefix, &ebsp).parsed.unwrap());
        let signals = messages
            .layer_payloads(0)
            .filter_map(|(header, offset, ..)| messages.film_grain_at(header, offset));
        assert!(signals.eq(samples.iter().map(|s| s.1)));
    }
}

#[test]
fn maximal_overlapping_models_are_charged_even_if_an_earlier_message_used_the_budget() {
    let mut b = MsbBitWriter::new();
    b.write_bits(13, 7).unwrap();
    for _ in 0..3 {
        b.write_bits(8, 255).unwrap();
        b.write_bits(3, 5).unwrap();
        for _ in 0..256 {
            b.write_bytes(&[0, 255]).unwrap();
            b.write_bits(6, 63).unwrap();
        }
    }
    b.write_bit(true);
    let body = finish(b);
    let mut msg = vec![19];
    msg.resize(1 + body.len() / 255, 255);
    msg.push((body.len() % 255) as u8);
    msg.extend(body);
    let cost = 3 * 256 * size_of::<VvcFilmGrainInterval>();
    let limit = MAX_SEI_DETAIL_HEAP_BYTES / cost;
    let mut rbsp = msg.repeat(limit + 1);
    rbsp.extend([19, 1, 0xc0, 0x80]);
    let sei = plain(Prefix, &rbsp_vec_to_ebsp_bytes(rbsp)).unwrap();
    assert_eq!(sei.messages.len(), limit);
    assert_eq!(sei.omitted_messages, 2);
    assert_eq!(sei.pu_payload_count(), limit + 2);
    assert_eq!(
        info(&sei).components[2].as_ref().unwrap().intervals.len(),
        256
    );
    assert_eq!(detail_bytes(&sei.messages[0].data), cost);
    assert_eq!(sei.omitted_picture_signals.len(), 2);
    let mut signals = sei
        .layer_payloads(0)
        .skip(limit)
        .map(|(header, offset, ..)| sei.film_grain_at(header, offset));
    assert_eq!(
        signals.next(),
        Some(Some(VvcFilmGrainSignal::Model {
            persistent: true,
            input_depths: Some([Some(8); 3]),
        }))
    );
    assert_eq!(signals.next(), Some(Some(VvcFilmGrainSignal::Cancelled)));
    assert_eq!(signals.next(), None);
    assert_eq!(
        sei.retained_heap_bytes(),
        limit * cost
            + buffer_bytes(&sei.messages)
            + buffer_bytes(&sei.omitted_pu_payloads)
            + buffer_bytes(&sei.omitted_picture_signals)
    );
}
