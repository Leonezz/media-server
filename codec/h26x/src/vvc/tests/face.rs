//! Independently encoded H.274 §8.36 messages. Their fields were also
//! read by VTM 24.0. URI strings and inline bytes are inert test data.
use super::*;
use crate::vvc::face::*;
use crate::{VvcNeuralBitstream, VvcNeuralMode};
use wire_codec::{BitWrite, MsbBitWriter};

const FACE:&[u8]=b"\xdf\x39\x11\xd0tag:example.org,2026:test\0urn:example:parameters\0\x26\x94\x72\x2a\x17\x70\x80";
const ENHANCE: &[u8] =
    b"\xe0\x38\x20\x8e\x80tag:example.org,2026:test\0urn:example:parameters\0\xae\x86\xd3\x58\x80";

fn face(m: &VvcSeiMessages) -> Arc<VvcGenerativeFaceVideo> {
    let VvcSeiPayload::GenerativeFaceVideo(v) = codec(m, 0) else {
        panic!("expected GFV")
    };
    v
}
fn enhancement(m: &VvcSeiMessages) -> Arc<VvcGenerativeEnhancementFaceVideo> {
    let VvcSeiPayload::GenerativeEnhancementFaceVideo(v) = codec(m, 0) else {
        panic!("expected GEFV")
    };
    v
}

fn at(tree: &SyntaxTree, path: &str, byte: u32, bit: u8, width: u32) {
    let v = node(tree, path);
    assert_eq!(v.span.start, BitPos::new(byte, bit), "{path}");
    assert_eq!(v.span.effective_bits, width);
    assert_eq!(tree.node_at_bit(v.span.start), BitHit::Node(v.id));
}

#[test]
fn vtm24_face_video_parameters_are_suffix_only_and_indexed_at_their_original_bits() {
    let (m, t) = valid(Suffix, FACE);
    let a = face(&m);
    assert_eq!(m.messages[0].interpreted_bits, 451);
    assert_eq!(
        (a.gfv_id, a.gfv_cnt, a.gfv_base_pic_flag),
        (7, 0, Some(true))
    );
    assert_eq!(a.gfv_nn_mode_idc, Some(VvcNeuralMode::Uri));
    assert!(a.gfv_nn_payload_byte.is_none() && !a.ignored());
    assert!(!format!("{a:?}").contains("urn:"));
    let Some(VvcFacePointData::Absolute(VvcFaceValues::Retained(points))) =
        &a.keypoints.as_ref().unwrap().points
    else {
        panic!()
    };
    assert_eq!(points.len(), 2);
    assert_eq!(
        (
            points[0].gfv_coordinate_x_abs,
            points[0].gfv_coordinate_x_sign_flag
        ),
        (0, None)
    );
    assert_eq!(
        (
            points[1].gfv_coordinate_x_abs,
            points[1].gfv_coordinate_x_sign_flag
        ),
        (2, Some(true))
    );
    assert_eq!(points[1].gfv_coordinate_y_abs, 3);
    let matrix = a.matrices.as_ref().unwrap();
    let kind = matrix.layout.as_ref().unwrap().types[0];
    assert_eq!(kind.gfv_matrix_type_idx, VvcFaceMatrixType::Mouth);
    assert_eq!(kind.dimensions(), (1, 1, 1));
    let Some(VvcMatrixData::Face(VvcFaceValues::Retained(values))) = &matrix.values else {
        panic!()
    };
    assert_eq!(
        (
            values[0].gfv_matrix_element_int,
            values[0].gfv_matrix_element_dec,
            values[0].gfv_matrix_element_sign_flag
        ),
        (0, 1, Some(true))
    );
    at(&t, "keypoints.point[1].gfv_coordinate_x_abs", 55, 0, 3);
    at(
        &t,
        "matrices.group[0].matrix[0].row[0].element[0].gfv_matrix_element_dec",
        58,
        0,
        2,
    );
    let (m, t) = valid(Suffix, ENHANCE);
    let e = enhancement(&m);
    assert_eq!(m.messages[0].interpreted_bits, 444);
    assert_eq!((e.gefv_id, e.gefv_gfv_id, e.gefv_gfv_cnt), (3, 7, 0));
    assert_eq!(
        e.gefv_pupil_coordinate_present_idx,
        Some(VvcFacePupils::Both)
    );
    assert_eq!(e.gefv_pupil_right_eye_dy_coordinate_abs, Some(1));
    assert_eq!(e.gefv_pupil_right_eye_dy_coordinate_sign_flag, Some(true));
    assert_eq!(e.gefv_pupil_left_eye_dy_coordinate_sign_flag, None);
    at(&t, "gefv_pupil_right_eye_dy_coordinate_sign_flag", 57, 3, 1);
    at(
        &t,
        "matrices.matrix[0].row[0].element[0].gefv_matrix_element_int",
        54,
        7,
        3,
    );
    for (data, bits) in [(FACE, 451), (ENHANCE, 444)] {
        assert!(matches!(
            valid(Prefix, data).0.messages[0].data,
            SeiData::Opaque
        ));
        check_prefix(data[0], &data[2..], bits, true);
        check_prefix(data[0], &data[2..], bits + 1, false);
    }
}

fn header(id: u64, count: u64) -> MsbBitWriter {
    let mut b = MsbBitWriter::new();
    b.write_ue(id).unwrap();
    b.write_ue(count).unwrap();
    b
}

fn frame(kind: u8, mut b: MsbBitWriter) -> Vec<u8> {
    b.write_bit(true);
    b.byte_align_zero();
    frame_then_transfer(kind, &b.into_vec())
}

#[test]
fn face_nested_bytes_are_an_exact_logical_range_with_physical_escapes() {
    let mut b = header(0, 0);
    b.write_bits(2, 3).unwrap(); // base, inline
    b.write_ue(0).unwrap();
    b.write_bits(4, 2).unwrap(); // no key, high confidence, coordinates, not predicted
    b.write_bits(6, 0b110110).unwrap(); // precision 1, one point, 2D zero, no matrix
    b.byte_align_zero();
    b.write_bytes(&[0, 0, 1, 0, 0, 2, 0x80]).unwrap();
    let raw = b.into_vec();
    let (m, t) = valid(Suffix, &frame_then_transfer(223, &raw));
    assert_eq!(
        face(&m).gfv_nn_payload_byte,
        Some(VvcNeuralBitstream { offset: 2, len: 7 })
    );
    assert_eq!(t.ebsp_escapes, [6, 10]);
    let n = node(&t, "gfv_nn_payload_byte");
    assert!(t.coverage_map().is_opaque(n.id));
    assert_eq!(n.span.effective_bits, 56);
    assert_eq!(n.span.byte_range(), 4..13);
    for (bits, ok) in [(15, true), (16, true), (17, false), (24, true), (72, true)] {
        check_prefix(223, &raw, bits, ok);
    }
}

#[test]
fn face_missing_prediction_dimensions_do_not_turn_the_suffix_into_extensions() {
    for (kind, id, head, bits, reason) in [
        (223, 1, 0b011, 3, VvcFacePrediction::Keypoints),
        (223, 1, 0b0011, 4, VvcFacePrediction::Matrices),
        (224, 1, 0b11, 2, VvcFacePrediction::EnhancementMatrices),
    ] {
        let mut b = header(id, 1);
        if kind == 224 {
            b.write_ue(1).unwrap();
        }
        b.write_bits(bits, head).unwrap();
        b.write_bits(16, 0).unwrap();
        let (m, _) = valid(Suffix, &frame(kind, b));
        assert_eq!(
            m.messages[0].interpreted_bits,
            if kind == 224 { 9 + bits } else { 6 + bits }
        );
        let needed = if kind == 224 {
            enhancement(&m).needs_prediction()
        } else {
            face(&m).needs_prediction()
        };
        assert_eq!(needed, Some(reason));
    }
}

fn result(raw: &[u8]) -> VvcSeiPayload {
    let plain = plain(Suffix, raw).unwrap();
    let inspected = inspect(Suffix, raw);
    assert_eq!(inspected.parsed.unwrap(), plain);
    assert_eq!(plain.messages.len(), 2);
    assert_eq!(plain.messages[1].header.kind, 147);
    codec(&plain, 0)
}

fn invalid(raw: &[u8], field: &str, truncated: bool) {
    let value = result(raw);
    let VvcSeiPayload::Invalid(issue) = value else {
        panic!("{field}: expected issue, got {value:?}")
    };
    assert_eq!(issue == VvcSeiIssue::Truncated, truncated, "{field}");
    let t = inspect(Suffix, raw).tree;
    let n = node(&t, field);
    assert_eq!(
        n.status,
        if truncated {
            NodeStatus::Truncated
        } else {
            NodeStatus::Invalid
        }
    );
    assert_eq!(t.diagnostics[0].node_id, n.id);
    assert_eq!(t.diagnostics[0].span, n.span);
}

fn point(id: u64, count: u64, delta: bool, precision: u64, x: u64) -> Vec<u8> {
    let mut b = header(id, count);
    if count == 0 {
        b.write_bits(3, 4).unwrap();
    } // base, no NN, no key
    b.write_bits(2, 1).unwrap(); // low confidence off, coordinates present
    b.write_bit(delta);
    b.write_ue(precision).unwrap();
    b.write_ue(0).unwrap();
    b.write_bit(false);
    b.write_ue(x).unwrap();
    if x != 0 {
        b.write_bit(true);
    }
    b.write_ue(0).unwrap();
    b.write_bit(false);
    frame(223, b)
}

fn pupil(id: u64, source: u64, count: u64, precision: u64, x: u64) -> Vec<u8> {
    let mut b = header(id, source);
    b.write_ue(count).unwrap();
    if count == 0 {
        b.write_bits(2, 2).unwrap();
    }
    b.write_bits(3, 2).unwrap(); // no matrices, right eye only
    if count == 0 {
        b.write_ue(precision).unwrap();
    }
    b.write_ue(x).unwrap();
    if x != 0 {
        b.write_bit(false);
    }
    b.write_ue(0).unwrap();
    frame(224, b)
}

#[test]
fn face_ids_counts_reserved_intervals_and_full_33_bit_magnitudes() {
    for (id, ignore) in [
        (0, false),
        (255, false),
        (256, true),
        (511, true),
        (512, false),
        (0x7fff_ffff, false),
        (0x8000_0000, true),
        (0xffff_fffe, true),
    ] {
        let VvcSeiPayload::GenerativeFaceVideo(v) = result(&point(id, 65535, false, 31, 1 << 32))
        else {
            panic!()
        };
        assert_eq!(
            (u64::from(v.gfv_id), v.gfv_cnt, v.ignored()),
            (id, 65535, ignore)
        );
        let VvcSeiPayload::GenerativeEnhancementFaceVideo(v) =
            result(&pupil(id, 0xffff_fffe, 65535, 0, 1 << 33))
        else {
            panic!()
        };
        assert_eq!(
            (
                u64::from(v.gefv_id),
                v.gefv_gfv_id,
                v.gefv_gfv_cnt,
                v.ignored()
            ),
            (id, 0xffff_fffe, 65535, ignore)
        );
    }
    let VvcSeiPayload::GenerativeFaceVideo(v) = result(&point(0, 0, true, 31, 1 << 33)) else {
        panic!()
    };
    let Some(VvcFacePointData::Delta(VvcFaceValues::Retained(p))) =
        &v.keypoints.as_ref().unwrap().points
    else {
        panic!()
    };
    assert_eq!(p[0].gfv_coordinate_dx_abs, 1 << 33);
    for (bad, path) in [
        (point(0xffff_ffff, 0, false, 0, 0), "gfv_id"),
        (point(0, 65536, false, 0, 0), "gfv_cnt"),
        (pupil(0xffff_ffff, 0, 0, 0, 0), "gefv_id"),
        (pupil(0, 0xffff_ffff, 0, 0, 0), "gefv_gfv_id"),
        (pupil(0, 0, 65536, 0, 0), "gefv_gfv_cnt"),
        (
            point(0, 0, false, 32, 0),
            "gfv_coordinate_precision_factor_minus1",
        ),
        (
            point(0, 0, true, 31, (1 << 33) + 1),
            "gfv_coordinate_dx_abs",
        ),
        (point(0, 0, false, 0, 3), "gfv_coordinate_x_abs"),
        (
            pupil(0, 0, 0, 0, 5),
            "gefv_pupil_right_eye_dx_coordinate_abs",
        ),
        (
            pupil(0, 0, 1, 0, (1 << 33) + 1),
            "gefv_pupil_right_eye_dx_coordinate_abs",
        ),
    ] {
        invalid(&bad, path, false);
    }
}

#[test]
fn face_chroma_keys_default_as_a_tuple_and_ignore_only_the_reserved_purpose() {
    for (purpose, explicit) in [(0, false), (255, true)] {
        let mut b = header(0, 0);
        b.write_bits(3, 5).unwrap(); // base, no network, chroma key
        b.write_ue(purpose).unwrap();
        b.write_bit(false);
        b.write_bit(explicit);
        if explicit {
            b.write_bits(8, 19).unwrap();
        }
        b.write_bit(false);
        b.write_bit(explicit);
        if explicit {
            b.write_bits(8, 255).unwrap();
            b.write_ue(255).unwrap();
        }
        b.write_bits(9, 0b010110110).unwrap(); // one 2D point
        let VvcSeiPayload::GenerativeFaceVideo(v) = result(&frame(223, b)) else {
            panic!()
        };
        assert!(!v.ignored());
        let k = v.chroma_key.unwrap();
        if explicit {
            assert_eq!(
                k.gfv_chroma_key_purpose_idc,
                VvcFaceChromaKeyPurpose::Reserved(255)
            );
            assert_eq!(k.component_values(), [None, Some(19), None]);
            assert_eq!(
                (
                    k.gfv_chroma_key_thr_lower,
                    k.gfv_chroma_key_thr_upper_delta_minus1
                ),
                (Some(255), Some(255))
            );
        } else {
            assert_eq!(k.component_values(), [Some(50), Some(220), Some(100)]);
            assert_eq!(
                (
                    k.gfv_chroma_key_thr_lower,
                    k.gfv_chroma_key_thr_upper_delta_minus1
                ),
                (None, None)
            );
        }
    }
    invalid(
        &frame_then_transfer(223, &[0xe0]),
        "gfv_matrix_present_flag",
        false,
    );
    invalid(
        &frame_then_transfer(224, &[0xf0]),
        "gefv_pupil_coordinate_present_idx",
        false,
    );
    let mut b = header(0, 0);
    b.write_bits(3, 5).unwrap();
    b.write_ue(256).unwrap();
    invalid(&frame(223, b), "gfv_chroma_key_purpose_idc", false);
}

fn matrices(ty: u64, n: u64, w: u64, h: u64) -> MsbBitWriter {
    let mut b = header(0, 0);
    b.write_bits(6, 0b100001).unwrap(); // base, no NN/key, no points, matrices
    b.write_ue(0).unwrap();
    b.write_ue(0).unwrap();
    b.write_bits(6, ty).unwrap();
    b.write_ue(n).unwrap();
    b.write_ue(w).unwrap();
    b.write_ue(h).unwrap();
    b
}

#[test]
fn face_matrix_counts_implicit_axes_and_reserved_groups_preserve_element_alignment() {
    let mut b = header(0, 0);
    b.write_bits(6, 0b100010).unwrap(); // base with absolute points
    b.write_ue(0).unwrap();
    b.write_ue(1).unwrap(); // two keypoints
    b.write_bit(true);
    b.write_ue(65535).unwrap(); // Z
    b.write_bits(7, 0x7f).unwrap(); // six zeros, matrices present
    b.write_ue(1).unwrap();
    b.write_ue(6).unwrap();
    let expected = [
        (2, 3, 3),
        (1, 3, 3),
        (3, 3, 3),
        (1, 3, 3),
        (1, 1, 3),
        (1, 1, 3),
        (1, 2, 1),
    ];
    for (ty, extra) in [
        (0, None),
        (1, Some(0)),
        (0, Some(1)),
        (4, None),
        (5, None),
        (6, None),
        (63, None),
    ] {
        b.write_bits(6, ty).unwrap();
        if ty < 2 {
            b.write_bit(extra.is_none());
            if let Some(info) = extra {
                b.write_ue(info).unwrap();
            }
        } else if ty == 63 {
            b.write_ue(0).unwrap();
            b.write_ue(1).unwrap();
            b.write_ue(0).unwrap();
        }
    }
    for (n, w, h) in expected {
        for _ in 0..n * w * h {
            b.write_bits(3, 4).unwrap();
        }
    }
    let VvcSeiPayload::GenerativeFaceVideo(v) = result(&frame(223, b)) else {
        panic!()
    };
    let layout = v.matrices.as_ref().unwrap().layout.as_ref().unwrap();
    assert!(layout.types.iter().map(|v| v.dimensions()).eq(expected));
    assert_eq!(
        layout.types.last().unwrap().gfv_matrix_type_idx,
        VvcFaceMatrixType::Reserved(63)
    );
    assert!(!v.ignored());
    for (bad, field) in [
        (matrices(0, 0, 0, 0), "gfv_matrix_type_idx"),
        (matrices(7, 1024, 0, 0), "gfv_num_matrices_minus1"),
        (matrices(31, 0, 1024, 0), "gfv_matrix_width_minus1"),
        (matrices(32, 0, 0, 1024), "gfv_matrix_height_minus1"),
    ] {
        invalid(&frame(223, bad), field, false);
    }
}

#[test]
fn face_matrix_work_is_input_bounded_and_late_errors_survive_detail_cutoff() {
    // This declares over a billion elements in just ten bytes.
    let huge = frame(223, matrices(7, 1023, 1023, 1023));
    let issue = result(&huge);
    assert_eq!(issue, VvcSeiPayload::Invalid(VvcSeiIssue::Truncated));
    let count = 64 * 1024;
    let mut b = matrices(7, 0, 1023, 63);
    for _ in 1..count {
        b.write_bits(2, 2).unwrap();
    }
    let mut bad = b.clone();
    bad.write_ue(u32::MAX.into()).unwrap();
    assert!(matches!(
        result(&frame(223, bad)),
        VvcSeiPayload::Invalid(VvcSeiIssue::Invalid(_))
    ));
    b.write_bits(2, 2).unwrap();
    let raw = frame(223, b);
    let m = plain(Suffix, &raw).unwrap();
    let v = face(&m);
    assert!(matches!(
        v.matrices.as_ref().unwrap().values,
        Some(VvcMatrixData::Face(VvcFaceValues::Omitted { count: 65536 }))
    ));
    assert!(m.retained_heap_bytes() < MAX_SEI_DETAIL_HEAP_BYTES);
}

#[test]
fn face_truncated_prediction_keeps_the_last_certain_flag_and_d9_may_stop_there() {
    invalid(
        &frame_then_transfer(223, &[0xe2]),
        "gfv_coordinate_precision_factor_minus1",
        true,
    );
    for (ty, byte, bits, path) in [
        (223, 0xc6, 7, "gfv_kps_pred_flag"),
        (223, 0xc3, 8, "gfv_matrix_pred_flag"),
        (224, 0xec, 6, "gefv_matrix_pred_flag"),
    ] {
        let raw = frame_then_transfer(ty, &[byte]);
        invalid(&raw, path, false);
        check_prefix(ty, &[byte], bits, true);
    }
}

#[test]
fn face_network_and_matrix_limits_are_checked_beyond_optional_values() {
    let mut raw = FACE[2..FACE.len() - 1].to_vec();
    raw[1] |= 4;
    invalid(
        &frame_then_transfer(223, &raw),
        "gfv_nn_alignment_zero_bit_a",
        false,
    );
    raw[1] &= !4;
    raw[2] = b'a';
    invalid(&frame_then_transfer(223, &raw), "gfv_nn_tag_uri", false);
    let mut external = FACE[2..FACE.len() - 1].to_vec();
    let end = external.len() - 7;
    external.splice(
        end..end,
        std::iter::repeat_n(b'x', MAX_SEI_DETAIL_HEAP_BYTES),
    );
    let VvcSeiPayload::GenerativeFaceVideo(v) = result(&frame_then_transfer(223, &external)) else {
        panic!()
    };
    assert!(matches!(
        v.gfv_nn_uri,
        Some(crate::VvcNeuralText::Omitted(_))
    ));
    external.splice(
        end + MAX_SEI_DETAIL_HEAP_BYTES..end + MAX_SEI_DETAIL_HEAP_BYTES,
        b"%3z".iter().copied(),
    );
    invalid(&frame_then_transfer(223, &external), "gfv_nn_uri", false);
    let mut layer = header(0, 0);
    layer.write_bits(2, 3).unwrap();
    layer.write_ue(256).unwrap();
    invalid(&frame(223, layer), "gfv_nn_mode_idc", false);
    let mut sizes = header(0, 0);
    sizes.write_bits(6, 0b100001).unwrap();
    sizes.write_ue(0).unwrap();
    sizes.write_ue(64).unwrap();
    invalid(&frame(223, sizes), "gfv_num_matrix_types_minus1", false);
    let mut sizes = header(0, 0);
    sizes.write_bits(4, 0b1101).unwrap(); // cnt=0, base=1, no NN, matrices
    sizes.write_ue(0).unwrap();
    sizes.write_ue(1024).unwrap();
    invalid(&frame(224, sizes), "gefv_num_matrices_minus1", false);
}

#[test]
fn face_and_enhancement_charge_both_shared_allocations_once() {
    let text = b"tag:example.org,2026:test".len() + b"urn:example:parameters".len();
    let header = 2 * size_of::<usize>();
    for (raw, expected, layout) in [
        (
            FACE,
            size_of::<VvcGenerativeFaceVideo>()
                + 2 * size_of::<VvcFaceKeypoint>()
                + size_of::<VvcFaceMatrixElement>(),
            size_of::<VvcFaceMatrixLayout>() + size_of::<VvcFaceMatrixDescriptor>(),
        ),
        (
            ENHANCE,
            size_of::<VvcGenerativeEnhancementFaceVideo>()
                + size_of::<VvcEnhancementMatrixElement>(),
            size_of::<VvcEnhancementMatrixLayout>() + size_of::<VvcEnhancementMatrixSize>(),
        ),
    ] {
        let m = plain(Suffix, raw).unwrap();
        let bytes = header + layout;
        let predictor = m.face_video_payloads().next().unwrap().3.unwrap();
        assert_eq!(predictor.retained_heap_bytes(), bytes);
        assert_eq!(
            detail_bytes(&m.messages[0].data),
            header + expected + text + bytes
        );

        // Equal signal counts keep descriptor and index capacities fixed.
        // Beyond the detail limit, only the predictor retains the shared layout.
        let indexed = |data: &[u8]| {
            let mut rbsp = [5, 0].repeat(MAX_SEI_MESSAGES);
            rbsp.extend(data);
            let m = plain(Suffix, &rbsp_vec_to_ebsp_bytes(rbsp)).unwrap();
            assert_eq!(m.omitted_messages, 1);
            m.retained_heap_bytes()
        };
        assert_eq!(indexed(raw), indexed(&[raw[0], 0, 0x80]) + bytes);
    }
}

#[test]
fn face_identifiers_and_layouts_survive_detail_omission_with_an_aggregate_cap() {
    let mut raw = [5, 0].repeat(MAX_SEI_MESSAGES);
    let start = raw.len() as u32;
    raw.extend_from_slice(&FACE[..FACE.len() - 1]);
    raw.extend_from_slice(ENHANCE);
    let m = plain(Suffix, &rbsp_vec_to_ebsp_bytes(raw)).unwrap();
    assert_eq!(m.omitted_messages, 2);
    let mut events = m.face_video_payloads();
    let (_, offset, signal, layout) = events.next().unwrap();
    assert_eq!((offset, signal.instance()), (start + 2, Some((7, 0))));
    let Some(VvcFaceVideoLayout::Face {
        keypoints: Some(k),
        matrices: Some(layout),
    }) = layout.map(VvcFaceVideoPredictor::layout)
    else {
        panic!()
    };
    assert_eq!(
        (k.gfv_num_kps_minus1, layout.types[0].dimensions()),
        (1, (1, 1, 1))
    );
    let (_, offset, signal, layout) = events.next().unwrap();
    assert_eq!((offset, signal.instance()), (start + 61, Some((7, 0))));
    assert!(matches!(
        signal,
        VvcFaceVideoSignal::Enhancement {
            id: 3,
            pupil_max: Some(1),
            ..
        }
    ));
    assert!(matches!(
        layout.map(VvcFaceVideoPredictor::layout),
        Some(VvcFaceVideoLayout::Enhancement {
            pupil_precision_minus1: Some(2),
            ..
        })
    ));
    assert!(events.next().is_none());
    assert_eq!(
        plain(Prefix, FACE).unwrap().face_video_payloads().count(),
        0
    );

    let mut b = header(0, 0);
    b.write_bits(4, 0b1101).unwrap(); // cnt 0, base, no NN, matrices
    b.write_ue(0).unwrap();
    b.write_ue(1023).unwrap();
    for _ in 0..1024 {
        b.write_bits(2, 3).unwrap();
    } // sizes 1x1
    for _ in 0..1024 {
        b.write_bits(2, 2).unwrap();
    } // zeros
    b.write_bits(2, 0).unwrap();
    b.write_bit(true);
    b.byte_align_zero();
    let data = b.into_vec();
    let mut record = vec![224];
    record.resize(1 + data.len() / 255, 255);
    record.push((data.len() % 255) as u8);
    record.extend(data);
    let exact = VvcSeiMessages::MAX_LAYER_TARGETS / 1024;
    let mut raw = record.repeat(exact);
    raw.push(0x80);
    let m = plain(Suffix, &rbsp_vec_to_ebsp_bytes(raw)).unwrap();
    assert_eq!(m.face_video_payloads().count(), exact);
    assert_eq!(m.targeted_ids, VvcSeiMessages::MAX_LAYER_TARGETS);
    assert!(m.omitted_messages > 0);
    let mut raw = record.repeat(exact + 1);
    raw.push(0x80);
    assert!(matches!(
        plain(Suffix, &rbsp_vec_to_ebsp_bytes(raw)),
        Err(SeiError::Framing(wire_codec::WireCodecError::LengthOverflow{value,max})) if value==max+1024 && max==VvcSeiMessages::MAX_LAYER_TARGETS
    ));
}

fn contextual(base: &[u8], raw: &[u8]) -> (VvcSeiMessages, SyntaxTree) {
    let message = plain(Suffix, base).unwrap();
    let (_, _, base_signal, layout) = message.face_video_payloads().next().unwrap();
    let signal = match base_signal {
        VvcFaceVideoSignal::Face { id, .. } => VvcFaceVideoSignal::Face {
            id,
            count: 1,
            base: false,
            network: None,
            chroma_key: false,
            fusion: None,
            prediction: Some(VvcFacePrediction::Keypoints),
        },
        VvcFaceVideoSignal::Enhancement { id, face_id, .. } => VvcFaceVideoSignal::Enhancement {
            id,
            face_id,
            count: 1,
            base: false,
            network: None,
            prediction: Some(VvcFacePrediction::EnhancementMatrices),
            pupil_max: None,
        },
        _ => panic!(),
    };
    let lookup = |offset| (offset == 2).then(|| (signal, layout.unwrap().clone()));
    let mut ordinary = ByteReader::from_slice(raw);
    let parsed = Suffix
        .read_in_layer_with_layouts(
            &mut ordinary,
            Sei::<()>::F.payload_bytes,
            0,
            0,
            |_| None,
            lookup,
        )
        .unwrap();
    assert!(ordinary.is_empty());
    let report = inspect_rbsp(Sei::<()>::SCHEMA.root, raw, |b| {
        Suffix.read_rbsp(
            b,
            raw,
            Some(0),
            Some(Lookup {
                temporal_id: 0,
                resolve: &|_| None,
                face: &lookup,
            }),
        )
    });
    assert_eq!(parsed, report.parsed.unwrap());
    assert_eq!(parsed.messages[1].header.kind, 147);
    (parsed, report.tree)
}

#[test]
fn face_video_known_base_resolves_keypoints_and_distinct_fraction_encodings() {
    // Two 2D keypoints, one 1x1 mouth matrix. GFV encodes its
    // fractional difference with ue(v), despite a 2-bit base fraction.
    let mut b = header(7, 1);
    b.write_bits(3, 3).unwrap();
    b.write_bits(4, 15).unwrap(); // two pairs of zero differences
    b.write_bits(3, 7).unwrap(); // matrices, prediction, integer zero
    b.write_ue(2).unwrap();
    b.write_bit(true);
    let raw = frame(223, b);
    let (m, t) = contextual(FACE, &raw);
    let g = face(&m);
    assert_eq!(g.needs_prediction(), None);
    assert_eq!(m.messages[0].interpreted_bits, 24);
    at(&t, "keypoints.point[1].gfv_coordinate_dy_abs", 4, 0, 1);
    at(
        &t,
        "matrices.group[0].matrix[0].row[0].element[0].gfv_matrix_delta_element_dec",
        4,
        4,
        3,
    );
    let Some(VvcMatrixData::FaceDelta(VvcFaceValues::Retained(v))) =
        &g.matrices.as_ref().unwrap().values
    else {
        panic!()
    };
    assert_eq!(v[0].gfv_matrix_delta_element_dec, 2);
    assert_eq!(v[0].gfv_matrix_delta_element_sign_flag, Some(true));
    assert_eq!(
        face(&plain(Suffix, &raw).unwrap()).needs_prediction(),
        Some(VvcFacePrediction::Keypoints)
    );
    // GEFV uses u(v) for a delta fraction and infers the earlier pupil
    // precision. The latter has no physical field in this payload.
    for dx in [16, 17] {
        let mut b = header(3, 7);
        b.write_ue(1).unwrap();
        b.write_bits(3, 7).unwrap();
        b.write_bits(2, 2).unwrap();
        b.write_bit(false);
        b.write_bits(2, 2).unwrap();
        b.write_ue(dx).unwrap();
        b.write_bit(true);
        b.write_ue(0).unwrap();
        let raw = frame(224, b);
        let (m, t) = contextual(ENHANCE, &raw);
        assert_eq!(
            enhancement(&plain(Suffix, &raw).unwrap()).needs_prediction(),
            Some(VvcFacePrediction::EnhancementMatrices)
        );
        at(
            &t,
            "matrices.matrix[0].row[0].element[0].gefv_matrix_delta_element_dec",
            4,
            2,
            2,
        );
        let point = node(&t, "gefv_pupil_right_eye_dx_coordinate_abs");
        assert_eq!(point.span.start, BitPos::new(4, 7));
        if dx == 16 {
            let p = enhancement(&m);
            assert_eq!(m.messages[0].interpreted_bits, 34);
            assert_eq!(p.gefv_pupil_right_eye_dx_coordinate_abs, Some(16));
            assert_eq!(p.gefv_pupil_coordinate_precision_factor_minus1, None);
            assert!(
                t.find_by_path("gefv_pupil_coordinate_precision_factor_minus1")
                    .is_none()
            );
        } else {
            assert!(matches!(codec(&m, 0), VvcSeiPayload::Invalid(_)));
            assert_eq!(point.status, NodeStatus::Invalid);
            assert_eq!(t.diagnostics[0].node_id, point.id);
        }
    }
}

#[test]
fn face_video_prediction_does_not_borrow_the_next_message_or_drop_affine_prerequisites() {
    let mut b = header(7, 1);
    b.write_bits(3, 3).unwrap();
    let truncated = frame(223, b);
    // Three remaining bits are enough to keep the undecided raw prefix,
    // but not to supply both points of this particular base.
    assert_eq!(
        face(&plain(Suffix, &truncated).unwrap()).needs_prediction(),
        Some(VvcFacePrediction::Keypoints)
    );
    let (m, t) = contextual(FACE, &truncated);
    assert!(matches!(
        codec(&m, 0),
        VvcSeiPayload::Invalid(VvcSeiIssue::Truncated)
    ));
    assert!(!t.diagnostics.is_empty());

    let mut b = header(7, 0);
    b.write_bits(12, 0b100010110111).unwrap(); // one point, matrices present
    b.write_bits(2, 3).unwrap(); // precision 1 and one descriptor
    b.write_bits(7, 1).unwrap(); // affine, count follows keypoints
    b.write_bits(8, 0xaa).unwrap(); // one 2x2 zero matrix
    let base = frame(223, b);
    let mut b = header(7, 1);
    b.write_bits(4, 3).unwrap(); // no coordinates, matrix prediction
    b.write_bits(8, 255).unwrap();
    let (m, t) = contextual(&base, &frame(223, b));
    assert!(matches!(codec(&m, 0), VvcSeiPayload::Invalid(_)));
    let n = node(&t, "gfv_matrix_pred_flag");
    assert_eq!(n.status, NodeStatus::Invalid);
    assert_eq!(t.diagnostics[0].node_id, n.id);
}
