//! Independent H.274 §8.28 vectors and VTM 24.0 signalling. No model is loaded.
use super::*;
use crate::vvc::neural::*;
use wire_codec::{BitWrite, MsbBitWriter};

// VTM 24.0, --SEINNPFCEnabled=1 --SEINNPFCId0=7 --SEINNPFCModeIdc0=1,
// single 10-bit luma input/output with fixed 16 x 16 patches.
const VTM_C:&[u8]=b"\x00\x01\x11\x40tag:example.org,2026:nn\0urn:example:filter\0\xcb\x6a\xd8\x40\x21\x88\xcc\x01\x00\xe0";
const VTM_A: &[u8] = &[0x10, 0xc5, 0x10];

fn characteristic(m: &VvcSeiMessages) -> Arc<VvcNeuralFilterCharacteristics> {
    let VvcSeiPayload::NeuralFilterCharacteristics(c) = codec(m, 0) else {
        panic!()
    };
    c
}
fn activation(m: &VvcSeiMessages) -> Arc<VvcNeuralFilterActivation> {
    let VvcSeiPayload::NeuralFilterActivation(a) = codec(m, 0) else {
        panic!()
    };
    a
}

#[test]
fn neural_vtm24_message_boundaries_and_identifiers_in_both_placements() {
    for placement in [Prefix, Suffix] {
        let mut both = vec![210, 57];
        both.extend(VTM_C);
        both.extend([211, 3]);
        both.extend(VTM_A);
        both.push(0x80);
        let (mut m, t) = valid(placement, &both);
        let c = characteristic(&m);
        assert_eq!(
            (c.nnpfc_id, c.nnpfc_purpose, c.nnpfc_base_flag, c.ignored()),
            (7, 1, true, false)
        );
        assert_eq!(c.nnpfc_mode_idc, VvcNeuralMode::Uri);
        assert_eq!(
            c.nnpfc_uri,
            Some(VvcNeuralText::Retained("urn:example:filter".into()))
        );
        assert!(!format!("{c:?}").contains("urn:"));
        let p = c.properties.as_ref().unwrap();
        assert_eq!(p.format.nnpfc_patch_width_minus1, Some(15));
        assert_eq!(p.format.input_pictures(), 1);
        assert_eq!(
            p.format.tensor.nnpfc_inp_tensor_luma_bitdepth_minus8,
            Some(2)
        );
        assert_eq!(
            p.format.tensor.nnpfc_out_tensor_chroma_bitdepth_minus8,
            None
        );
        let complexity = p.complexity.unwrap();
        assert_eq!(
            (
                complexity.nnpfc_num_parameters_idc,
                complexity.nnpfc_num_kmac_operations_idc,
                complexity.nnpfc_total_kilobyte_size
            ),
            (6, 2, 512)
        );
        assert_eq!(complexity.max_parameters(), Some(131071));
        let tag = node(&t, "nnpfc_tag_uri");
        assert_eq!(tag.span.byte_range(), 6..30);
        let id = node(&t, "nnpfc_id");
        assert_eq!(id.span.start, BitPos::new(4, 0));
        assert_eq!(id.span.effective_bits, 7);
        assert!(
            id.semantics()
                .refs()
                .any(|r| r.spec == &media_standards::H274_V4 && r.clause == Some("8.28.1.1"))
        );
        assert_eq!(t.node_at_bit(id.span.start), BitHit::Node(id.id));
        let target = node(&t, "nnpfa_target_id");
        assert_eq!(target.span.start, BitPos::new(61, 0));
        assert_eq!(target.span.effective_bits, 7);
        m.messages.remove(0);
        let a = activation(&m);
        assert_eq!(a.nnpfa_target_id, 7);
        let a = a.activation.as_ref().unwrap();
        assert!(a.nnpfa_target_base_flag && a.nnpfa_persistence_flag);
        assert_eq!(a.nnpfa_no_foll_clvs_flag, Some(false));
        assert_eq!(a.nnpfa_output_flag.as_ref(), [true]);
        assert_eq!(a.extension.as_ref().unwrap().nnpfa_seed, None);
    }
    // VTM without --SEINNPostFilterActivationOutputFlag=1 emits three
    // zero extension flags to the end of the payload without the D.2.1 marker.
    malformed_field(211, &[0x10, 0xc8], "payload_bit_equal_to_one", false);
    let mut broken = VTM_C.to_vec();
    broken[3] |= 0x10;
    malformed_field(
        210,
        &broken,
        "uri_alignment[0].nnpfc_alignment_zero_bit_a",
        false,
    );
    broken[3] &= !0x10;
    broken[4] = b'f';
    malformed_field(210, &broken, "nnpfc_tag_uri", false);
    for (n, ok) in [
        (15, false),
        (16, true),
        (17, false),
        (22, false),
        (23, true),
        (24, true),
        (25, false),
        (27, true),
        (32, true),
        (40, false),
        (223, false),
        (224, true),
        (225, false),
        (376, true),
    ] {
        check_prefix(210, VTM_C, n, ok);
    }
    for (n, ok) in [
        (1, false),
        (6, false),
        (7, true),
        (8, true),
        (12, true),
        (13, false),
        (15, true),
        (16, true),
        (19, true),
    ] {
        check_prefix(211, VTM_A, n, ok);
    }
}

fn head(purpose: u16, id: u64, base: bool, mode: u64) -> MsbBitWriter {
    let mut b = MsbBitWriter::new();
    b.write_bits(16, purpose.into()).unwrap();
    b.write_ue(id).unwrap();
    b.write_bit(base);
    b.write_ue(mode).unwrap();
    b
}
fn update(id: u64, model: &[u8]) -> Vec<u8> {
    let mut b = head(0, id, false, 0);
    b.write_bit(false);
    b.byte_align_zero();
    b.write_bytes(model).unwrap();
    b.into_vec()
}

#[test]
fn neural_boundaries_and_raw_model_range_are_independent_of_detail_budget() {
    // Synthetic external bytes test only b(8) delimitation, including a
    // final 0x80 belonging to the external format, not an extension marker.
    let body = update(0, &[0, 0, 1, 0, 0, 2, 0x80]);
    let frame = frame_then_transfer(210, &body);
    let (m, t) = valid(Prefix, &frame);
    let c = characteristic(&m);
    assert_eq!(
        c.nnpfc_payload_byte,
        Some(VvcNeuralBitstream { offset: 3, len: 7 })
    );
    assert_eq!(m.messages[0].interpreted_bits, 80);
    let model = node(&t, "nnpfc_payload_byte");
    assert!(t.coverage_map().is_opaque(model.id));
    assert_eq!(model.span.byte_range(), 5..14);
    assert_eq!(model.span.effective_bits, 56);
    assert_eq!(t.ebsp_escapes, [7, 11]);
    for epb in [7, 11] {
        assert_eq!(
            t.node_at_bit(BitPos::new(epb, 0)),
            BitHit::EmulationPreventionByte {
                byte: epb,
                enclosing_node: Some(model.id)
            }
        );
    }
    for (n, ok) in [(24, true), (25, false), (32, true), (77, false), (80, true)] {
        check_prefix(210, &body, n, ok);
    }
    let large = update(0, &vec![0x81; MAX_SEI_DETAIL_HEAP_BYTES + 1]);
    let big = plain(Prefix, &frame_then_transfer(210, &large)).unwrap();
    assert_eq!(m.retained_heap_bytes(), big.retained_heap_bytes());
    assert_eq!(
        characteristic(&big).nnpfc_payload_byte.unwrap().len as usize,
        MAX_SEI_DETAIL_HEAP_BYTES + 1
    );
    for (id, ignored) in [
        (255, false),
        (256, true),
        (511, true),
        (512, false),
        (0x7fffffff, false),
        (0x80000000, true),
        (0xfffffffe, true),
    ] {
        let (m, _) = valid(Prefix, &frame_then_transfer(210, &update(id, &[1])));
        let c = characteristic(&m);
        assert_eq!((u64::from(c.nnpfc_id), c.ignored()), (id, ignored));
    }
    malformed_field(210, &update(0xffffffff, &[0]), "nnpfc_id", false);
    let mut b = head(1, 0, true, 0);
    b.write_bit(false);
    malformed_field(210, &b.into_vec(), "nnpfc_property_present_flag", false);
    let mut b = head(1, 0, false, 256);
    b.write_bit(false);
    malformed_field(210, &b.into_vec(), "nnpfc_mode_idc", false);
    let mut b = head(1, 0, false, 255);
    b.write_bit(false);
    b.write_rbsp_trailing_bits();
    assert!(characteristic(&valid(Prefix, &frame_then_transfer(210, &b.into_vec())).0).ignored());
}

fn a_header(id: u64, flags: u64) -> MsbBitWriter {
    let mut b = MsbBitWriter::new();
    b.write_ue(id).unwrap();
    b.write_bits(4, 0b0011).unwrap(); // activate once, target base, exclude previous CLVS
    b.write_ue(flags).unwrap();
    b
}

#[test]
fn neural_activation_extensions_are_bounded_and_shift_is_pon_only() {
    let mut b = a_header(0xffff_fffe, 64);
    b.write_bits(64, u64::MAX).unwrap();
    b.write_bit(true);
    b.byte_align_zero();
    b.write_bytes("声\0".as_bytes()).unwrap();
    b.write_bit(true);
    b.write_bits(16, 0x1234).unwrap();
    b.write_bit(false);
    b.write_rbsp_trailing_bits();
    let (m, t) = valid(Prefix, &frame_then_transfer(211, &b.into_vec()));
    let a = activation(&m);
    assert_eq!(a.nnpfa_target_id, 0xffff_fffe);
    let a = a.activation.as_ref().unwrap();
    assert_eq!(a.nnpfa_output_flag.len(), 64);
    let ext = a.extension.as_ref().unwrap();
    assert_eq!(ext.nnpfa_prompt, Some(VvcNeuralText::Retained("声".into())));
    assert_eq!(ext.nnpfa_seed, Some(0x1234));
    assert_eq!(node(&t, "nnpfa_target_id").span.effective_bits, 63);
    malformed_field(
        211,
        &a_header(1, 65).into_vec(),
        "nnpfa_num_output_entries",
        false,
    );
    malformed_field(
        211,
        &a_header(0xffffffff, 0).into_vec(),
        "nnpfa_target_id",
        false,
    );
    let mut b = a_header(0, 0);
    b.write_bit(true);
    b.byte_align_zero();
    b.write_bytes(&[0, 0x20]).unwrap();
    malformed_field(211, &b.into_vec(), "nnpfa_prompt", false);
    let (cancel, _) = valid(Prefix, &frame_then_transfer(211, &[0xe0]));
    assert!(activation(&cancel).activation.is_none());
    for shift in [0, 62, 63] {
        let mut b = a_header(0, 0);
        b.write_bits(3, 1).unwrap();
        b.write_ue(shift).unwrap();
        b.write_rbsp_trailing_bits();
        let body = b.into_vec();
        malformed_field(211, &body, "nnpfa_input_pic_shift_flag", false);
        let mut wrapper = vec![0, 0, 0, 0, 211, body.len() as u8];
        wrapper.extend(body);
        let report = inspect(Prefix, &frame_then_transfer(214, &wrapper));
        if shift > 62 {
            assert_eq!(
                node(&report.tree, "nnpfa_num_input_pic_shift_minus1").status,
                NodeStatus::Invalid
            );
        } else {
            let m = report.parsed.unwrap();
            let VvcSeiPayload::ProcessingOrderNesting(p) = codec(&m, 0) else {
                panic!()
            };
            let crate::VvcProcessingDetail::Parsed(data) = &p.entries[0].message.detail else {
                panic!()
            };
            let SeiData::Codec(VvcSeiPayload::NeuralFilterActivation(a)) = &**data else {
                panic!()
            };
            assert_eq!(
                a.activation
                    .as_ref()
                    .unwrap()
                    .extension
                    .as_ref()
                    .unwrap()
                    .nnpfa_num_input_pic_shift_minus1,
                Some(shift as u8)
            );
        }
    }
}

fn base(purpose: u16) -> MsbBitWriter {
    let mut b = head(purpose, 7, true, 0);
    b.write_bit(true);
    b
}

fn geometry(purpose: u16) -> MsbBitWriter {
    let mut b = base(purpose);
    b.write_ue(0).unwrap();
    if purpose & 32 != 0 {
        b.write_bits(2, 1).unwrap();
    }
    if purpose & 4 != 0 {
        for v in [15, 0, 0, 15] {
            b.write_ue(v).unwrap();
        }
    }
    if purpose & 128 != 0 {
        for v in [-65536, 65536, -1, 0] {
            b.write_se(v).unwrap();
        }
    }
    b
}

fn patch(purpose: u16) -> MsbBitWriter {
    let mut b = geometry(purpose);
    b.write_bit(false);
    for v in [0, 0, 0, 0, 0] {
        b.write_ue(v).unwrap();
    }
    b.write_bit(false);
    if purpose & 128 == 0 {
        b.write_ue(16383).unwrap();
        b.write_bit(false);
    }
    for v in [0, 32766, 0] {
        b.write_ue(v).unwrap();
    }
    b
}

fn inline(mut b: MsbBitWriter) -> Vec<u8> {
    b.byte_align_zero();
    // Deliberately opaque test bytes, not a neural network.
    b.write_bytes(&[0xab, 0xcd]).unwrap();
    b.into_vec()
}

fn metadata(purpose: u16, count: u64, values: u64) -> MsbBitWriter {
    let mut b = patch(purpose);
    b.write_bit(false);
    b.write_ue(count).unwrap();
    b.write_bits(if purpose & 132 != 0 { 6 } else { 4 }, values)
        .unwrap();
    b
}

#[test]
fn neural_dynamic_extension_length_and_reserved_data_never_consume_the_model() {
    for n in [4, 5, 67, 68, 69, 2048] {
        let mut b = metadata(1, n, 14);
        let start = b.bits_written();
        for _ in 4..n {
            b.write_bit(false);
        }
        let body = inline(b);
        let (m, t) = valid(Prefix, &frame_then_transfer(210, &body));
        let c = characteristic(&m);
        assert!(!c.ignored());
        assert_eq!(
            c.nnpfc_payload_byte,
            Some(VvcNeuralBitstream {
                offset: (body.len() - 2) as u32,
                len: 2
            })
        );
        let p = c.properties.as_ref().unwrap();
        let ext = p.metadata.as_ref().unwrap();
        assert_eq!(ext.nnpfc_reserved_metadata_extension, n as u16 - 4);
        assert_eq!(
            ext.nnpfc_for_human_viewing_idc,
            crate::VvcProcessingSuitability::Optimal
        );
        if n > 4 {
            let reserved = node(&t, "chunks[0].nnpfc_reserved_metadata_extension");
            assert_eq!(
                reserved.desc.semantics.domain,
                Some(wire_codec::ValueDomain::Reserved)
            );
            assert_eq!(reserved.span.effective_bits, (n as u32 - 4).min(64));
        }
        if n == 69 {
            check_prefix(210, &body, start as u16, true);
            check_prefix(210, &body, start as u16 + 64, false);
            check_prefix(210, &body, start as u16 + 65, true);
        }
    }
    for n in [1, 3, 2049] {
        malformed_field(
            210,
            &inline(metadata(1, n, 0)),
            "nnpfc_num_metadata_extension_bits",
            false,
        );
    }
    malformed_field(
        210,
        &inline(metadata(1, 4, 5)),
        "nnpfc_for_machine_analysis_idc",
        false,
    );
    malformed_field(
        210,
        &inline(metadata(4, 6, 48)),
        "nnpfc_scan_type_idc",
        false,
    );
    let (m, _) = valid(
        Prefix,
        &frame_then_transfer(210, &inline(metadata(132, 6, 41))),
    );
    let c = characteristic(&m);
    let p = c.properties.as_ref().unwrap();
    assert_eq!(
        p.metadata.as_ref().unwrap().nnpfc_scan_type_idc,
        Some(VvcNeuralScanType::NoOverscan)
    );
    assert_eq!(
        p.format
            .spatial
            .unwrap()
            .nnpfc_spatial_extrapolation_left_offset,
        -65536
    );
    assert_eq!(
        p.format.resampling.unwrap().nnpfc_pic_height_denom_minus1,
        15
    );
    assert_eq!(p.format.nnpfc_constant_patch_size_flag, None);
    assert_eq!(p.format.nnpfc_patch_height_minus1, Some(32766));
    assert_eq!(p.format.nnpfc_extended_patch_height_cd_delta_minus1, None);
}

#[test]
fn neural_tag_cannot_borrow_terminator_from_model_or_following_fields() {
    let mut b = patch(0);
    b.write_bit(false);
    b.write_ue(160).unwrap();
    let start = b.bits_written();
    b.write_bit(true);
    b.byte_align_zero();
    b.write_bytes(b"tag:example,2026:x\0").unwrap();
    b.write_bits(4, 14).unwrap();
    let remaining = start + 160 - b.bits_written();
    for _ in 0..remaining {
        b.write_bit(false);
    }
    let body = inline(b);
    let (m, _) = valid(Prefix, &frame_then_transfer(210, &body));
    let c = characteristic(&m);
    let meta = c.properties.as_ref().unwrap().metadata.as_ref().unwrap();
    assert_eq!(
        meta.nnpfc_application_purpose_tag_uri,
        Some(VvcNeuralText::Retained("tag:example,2026:x".into()))
    );
    assert_eq!(meta.nnpfc_reserved_metadata_extension as usize, remaining);
    let mut b = patch(0);
    b.write_bit(false);
    b.write_ue(64).unwrap();
    b.write_bit(true);
    b.byte_align_zero();
    b.write_bytes(b"tag:abx\0").unwrap();
    malformed_field(210, &inline(b), "nnpfc_application_purpose_tag_uri", false);
}

fn complex(ty: u64, count: u64, kmac: u64, size: u64) -> Vec<u8> {
    let mut b = patch(1);
    b.write_bit(true);
    b.write_bits(2, ty).unwrap();
    if ty != 2 {
        b.write_bits(2, 3).unwrap();
    }
    b.write_bits(6, count).unwrap();
    for v in [kmac, size, 0] {
        b.write_ue(v).unwrap();
    }
    inline(b)
}

#[test]
fn neural_complexity_uses_distinct_unknown_reserved_and_overflow_values() {
    let max = 0xffff_fffe;
    for (ty, count, ignored, limit) in [
        (0, 0, false, None),
        (1, 52, false, Some(i64::MAX as u64)),
        (2, 2, false, Some(8191)),
        (3, 0, true, None),
        (0, 53, true, None),
    ] {
        let (m, _) = valid(
            Prefix,
            &frame_then_transfer(210, &complex(ty, count, max, max)),
        );
        let c = characteristic(&m);
        assert_eq!(c.ignored(), ignored);
        let p = c.properties.as_ref().unwrap().complexity.unwrap();
        assert_eq!(p.max_parameters(), limit);
        assert_eq!(
            p.nnpfc_log2_parameter_bit_length_minus3,
            (ty != 2).then_some(3)
        );
        assert_eq!(u64::from(p.nnpfc_total_kilobyte_size), max);
    }
    malformed_field(
        210,
        &complex(0, 1, max + 1, 0),
        "nnpfc_num_kmac_operations_idc",
        false,
    );
    malformed_field(
        210,
        &complex(0, 1, 0, max + 1),
        "nnpfc_total_kilobyte_size",
        false,
    );
}

#[test]
fn neural_multiple_inputs_and_optional_tensor_fields_are_independent() {
    let mut b = base(0x78);
    b.write_ue(63).unwrap();
    b.write_bits(64, 1).unwrap();
    b.write_bit(true);
    b.write_bits(2, 1).unwrap(); // colourize to 4:2:0
    for i in 0..63 {
        b.write_ue(if i == 62 { 63 } else { 0 }).unwrap();
    }
    b.write_ue(62).unwrap(); // temporal extrapolation
    b.write_bit(true);
    b.write_ue(1).unwrap();
    b.write_ue(7).unwrap();
    b.write_bit(true);
    b.byte_align_zero();
    b.write_bytes(b"text\0").unwrap();
    b.write_bit(true);
    b.write_bits(16, 65535).unwrap();
    // 8-bit luma in, 32-bit interleaved luma + chroma out
    for v in [0, 0, 1, 3, 24, 24] {
        b.write_ue(v).unwrap();
    }
    b.write_bit(true);
    b.write_bits(24, 0x010101).unwrap();
    b.write_bit(false);
    b.write_bit(true);
    b.write_ue(6).unwrap();
    b.write_ue(0).unwrap();
    b.write_bit(true);
    for v in [3, 3, 4, 255] {
        b.write_ue(v).unwrap();
    }
    b.write_bit(false);
    b.write_ue(0).unwrap();
    let (m, t) = valid(Prefix, &frame_then_transfer(210, &inline(b)));
    let c = characteristic(&m);
    let f = &c.properties.as_ref().unwrap().format;
    assert_eq!(f.input_pictures(), 64);
    assert_eq!(f.nnpfc_interpolated_pics[62], 63);
    assert_eq!(f.nnpfc_extrapolated_pics_minus1, Some(62));
    assert_eq!(f.tensor.nnpfc_inp_tensor_chroma_bitdepth_minus8, None);
    assert_eq!(f.tensor.nnpfc_out_tensor_chroma_bitdepth_minus8, Some(24));
    assert_eq!(f.tensor.nnpfc_seed, Some(65535));
    assert_eq!(f.tensor.nnpfc_chroma_sample_loc_type_frame, Some(6));
    assert_eq!(f.nnpfc_luma_padding_val, Some(255));
    assert_eq!(f.nnpfc_cb_padding_val, None);
    assert_eq!(
        node(&t, "inputs[63].nnpfc_input_pic_filtering_flag").value,
        SyntaxValue::Bool(true)
    );
    assert_eq!(
        node(&t, "intervals[62].nnpfc_interpolated_pics")
            .span
            .effective_bits,
        13
    );
    for (purpose, count) in [(1, 64), (8, 0)] {
        let mut b = base(purpose);
        b.write_ue(count).unwrap();
        malformed_field(210, &b.into_vec(), "nnpfc_num_input_pics_minus1", false);
    }
    let mut b = base(1);
    b.write_ue(1).unwrap();
    b.write_bits(2, 0).unwrap();
    malformed_field(
        210,
        &b.into_vec(),
        "inputs[1].nnpfc_input_pic_filtering_flag",
        false,
    );
    let mut b = base(8);
    b.write_ue(1).unwrap();
    b.write_bits(3, 0).unwrap();
    b.write_ue(0).unwrap();
    malformed_field(
        210,
        &b.into_vec(),
        "intervals[0].nnpfc_interpolated_pics",
        false,
    );
    let mut b = base(4);
    b.write_ue(0).unwrap();
    b.write_ue(16).unwrap();
    b.write_ue(0).unwrap();
    malformed_field(210, &b.into_vec(), "nnpfc_pic_width_denom_minus1", false);
}

#[test]
fn neural_late_bad_text_or_uri_survives_optional_storage_cutoff() {
    let mut b = a_header(0, 0);
    b.write_bit(true);
    b.byte_align_zero();
    let start = b.bits_written() / 8;
    let mut body = b.into_vec();
    body.resize(start + MAX_SEI_DETAIL_HEAP_BYTES + 1, b'x');
    body.extend([0, 0x20]);
    let frame = frame_then_transfer(211, &body);
    let (m, t) = valid(Prefix, &frame);
    let a = activation(&m);
    let ext = a.activation.as_ref().unwrap().extension.as_ref().unwrap();
    assert_eq!(
        ext.nnpfa_prompt,
        Some(VvcNeuralText::Omitted(
            (MAX_SEI_DETAIL_HEAP_BYTES + 1) as u32
        ))
    );
    assert!(m.retained_heap_bytes() < 4096);
    assert_eq!(
        node(&t, "nnpfa_prompt").span.byte_range().len(),
        MAX_SEI_DETAIL_HEAP_BYTES + 2
    );
    body[start + MAX_SEI_DETAIL_HEAP_BYTES] = 0xff;
    malformed_field(211, &body, "nnpfa_prompt", false);
    let mut body = VTM_C[..28].to_vec();
    body.extend(b"urn:");
    body.resize(body.len() + MAX_SEI_DETAIL_HEAP_BYTES, b'a');
    body.extend(b"%4z\0");
    body.extend(&VTM_C[47..]);
    malformed_field(210, &body, "nnpfc_uri", false);
}
