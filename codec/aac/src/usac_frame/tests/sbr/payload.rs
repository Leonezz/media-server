//! Hand-packed Table 48–54 payloads with a zero-band FD core.
use super::*;

const TES: &[u8] = &[0x1b, 8, 2, 0x59, 0];
const SHAPED: &[u8] = &[
    0x80, 0x00, 0x04, 0x10, 0x00, 0x2d, 0x8e, 0x80, 0x75, 0xd9, 0x48, 0x01,
];

fn payload(frame: &UsacFrame) -> &SbrPayload {
    &controls(frame).spectrum().unwrap().payload
}

fn pvc(frame: &UsacFrame) -> &PvcEnvelope {
    let EnvelopeData::Pvc(p) = &payload(frame).envelopes[0] else {
        panic!("missing PVC")
    };
    p
}

#[test]
fn explicit_levels_inter_tes_and_sines_keep_exact_bit_positions() {
    // FIXFIX with one envelope uses fine quantization despite bs_amp_res.
    // Absolute 45, codewords 100, 01, 1101, then four 00 codes.
    let (frame, t) = checked(TES, SHAPED);
    let data = payload(&frame);
    let EnvelopeData::Bands(rows) = &data.envelopes[0] else {
        panic!()
    };
    let row = &rows[0];
    assert_eq!(row.levels.start.unwrap().value(), 45);
    assert_eq!(row.levels.bs_codeword, [1, -1, 2, 0, 0, 0, 0]);
    assert_eq!(row.bs_inter_temp_shape_mode, Some(InterTesMode::Gamma4));
    let floor = &data.noise[0][0];
    assert_eq!(floor.start.unwrap().value(), 11);
    assert_eq!(floor.bs_codeword, [-1, 1, 0]);
    let sine = data.sinusoids[0].as_ref().unwrap();
    assert_eq!(sine.bs_sinusoidal_position, None);
    assert!(sine.harmonics.bs_add_harmonic[15]);
    span(
        &t,
        "sbr_envelope[0].envelope[0].band[1].bs_codeword",
        48,
        51,
    );
    span(
        &t,
        "sbr_envelope[0].envelope[0].band[3].bs_codeword",
        53,
        57,
    );
    span(&t, "bs_inter_temp_shape_mode", 66, 68);
    span(
        &t,
        "sbr_noise[0].noise[0].band[0].bs_noise_start_value_level",
        68,
        73,
    );
    span(
        &t,
        "sbr_sinusoidal_coding[0].band[15].bs_add_harmonic",
        95,
        96,
    );
    assert_eq!(frame.tail(), 96..96);
    let (frame, t) = checked(
        TES,
        &[0x80, 0x00, 0x04, 0x10, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00],
    );
    let EnvelopeData::Bands(rows) = &payload(&frame).envelopes[0] else {
        panic!()
    };
    assert_eq!(rows[0].bs_inter_temp_shape_mode, Some(InterTesMode::Gamma0));
    span(&t, "bs_inter_temp_shape_mode", 63, 65);
}

#[test]
fn coupled_pair_reads_level_noise_before_balance_envelopes() {
    let (frame, t) = checked(
        STEREO,
        &[
            0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x29, 0x00, 0x01, 0xa1, 0x2d, 0x00,
            0x76, 0x41, 0x00, 0x20, 0x20, 0x00,
        ],
    );
    let p = payload(&frame);
    let EnvelopeData::Bands(right) = &p.envelopes[1] else {
        panic!()
    };
    assert!(matches!(
        right[0].levels.start,
        Some(SbrStart::EnvelopeBalance(EnvelopeBalance {
            bs_env_start_value_balance: 18
        }))
    ));
    assert_eq!(right[0].levels.bs_codeword, [1, -1, 0, 0, 0, 0, 0]);
    assert_eq!(p.noise[0][0].start.unwrap().value(), 13);
    assert_eq!(p.noise[1][0].start.unwrap().value(), 3);
    assert_eq!(p.noise[1][0].bs_codeword, [-1, 1, 0]);
    span(
        &t,
        "sbr_noise[0].noise[0].band[0].bs_noise_start_value_level",
        86,
        91,
    );
    span(
        &t,
        "sbr_envelope[1].envelope[0].band[0].bs_env_start_value_balance",
        94,
        100,
    );
    span(
        &t,
        "sbr_noise[1].noise[0].band[0].bs_noise_start_value_balance",
        110,
        115,
    );
    for (ch, band) in [(0, 5), (1, 7)] {
        assert!(p.sinusoids[ch].as_ref().unwrap().harmonics.bs_add_harmonic[band]);
    }
}

#[test]
fn truncated_codes_do_not_borrow_from_the_next_field_or_access_unit() {
    for (len, field) in [
        (6, "sbr_envelope[0].envelope[0].band[1].bs_codeword"),
        (7, "sbr_envelope[0].envelope[0].band[3].bs_codeword"),
        (8, "sbr_envelope[0].envelope[0].band[7].bs_codeword"),
        (
            9,
            "sbr_noise[0].noise[0].band[0].bs_noise_start_value_level",
        ),
        (10, "sbr_sinusoidal_coding[0].band[0].bs_add_harmonic"),
        (11, "sbr_sinusoidal_coding[0].band[8].bs_add_harmonic"),
    ] {
        let (_, t) = rejected(TES, &SHAPED[..len]);
        let node = t.find_by_path(field).unwrap_or_else(|| panic!("{field}"));
        assert_eq!(node.status, NodeStatus::Truncated);
        assert_eq!(node.span.end, BitPos::from_byte(len));
        assert_eq!(t.diagnostics[0].node_id, node.id);
    }
    let mut extra = SHAPED.to_vec();
    extra.push(0);
    rejected(TES, &extra);
}

#[test]
fn pvc_variable_lengths_shrink_with_the_remaining_slots() {
    // Boundaries 7, 11, 13 take 4, 3 and 2 bits. The first ID is implicit
    // only as to its presence, never as to its value.
    let (frame, t) = checked(
        PVC,
        &[
            0x80, 0x00, 0x04, 0xf5, 0x9a, 0xa6, 0x17, 0x06, 0xc3, 0xd8, 0x86, 0xe0, 0x00,
        ],
    );
    let p = pvc(&frame);
    assert_eq!(p.division(), PvcDivision::Variable4);
    assert!(p.ns_mode);
    assert_eq!(
        p.ids(),
        [3, 3, 3, 3, 3, 3, 3, 15, 15, 15, 15, 8, 8, 92, 92, 92].map(Some)
    );
    span(&t, "segment[1].length", 63, 67);
    span(&t, "segment[2].length", 74, 77);
    span(&t, "segment[3].length", 84, 86);
    let (frame, t) = checked(
        PVC,
        &[
            0x80, 0x00, 0x04, 0xf5, 0x9a, 0xa6, 0x14, 0x05, 0x84, 0x75, 0xc0, 0x00,
        ],
    );
    span(&t, "segment[2].length", 74, 75);
    assert_eq!(pvc(&frame).segments()[2].length.unwrap().get(), 2);
    assert_eq!(pvc(&frame).ids()[15], Some(87));
    let (frame, _) = checked(
        PVC,
        &[
            0x80, 0x00, 0x04, 0xf5, 0x9a, 0xa6, 0x12, 0x2f, 0xcb, 0x00, 0x00,
        ],
    );
    assert_eq!(pvc(&frame).ids()[15], Some(44));
    let (_, t) = rejected(
        PVC,
        &[
            0x80, 0x00, 0x04, 0xf5, 0x9a, 0xa6, 0x12, 0x2f, 0xeb, 0x00, 0x00,
        ],
    );
    let n = t.find_by_path("segment[1].length").unwrap();
    assert_eq!(n.status, NodeStatus::Invalid);
    assert_eq!(t.diagnostics[0].node_id, n.id);
}

#[test]
fn pvc_requires_room_for_every_remaining_segment_at_the_declared_boundary() {
    // Table 54 still signals a one-bit length after 14 slots. A zero
    // advances to slot 15, leaving exactly one slot for the final ID.
    let (frame, t) = checked(
        PVC,
        &[
            0x80, 0x00, 0x04, 0xf5, 0x9a, 0xa6, 0x14, 0x05, 0xa4, 0x55, 0xc0, 0x00,
        ],
    );
    span(&t, "segment[2].length", 74, 75);
    span(&t, "segment[2].pvcID", 75, 82);
    assert_eq!(&pvc(&frame).ids()[14..], &[Some(17), Some(87)]);

    // Stop at the first impossible length even when the following ID
    // would be truncated. Each unparsed segment still needs one slot.
    for (bytes, path) in [
        (
            [0x80, 0x00, 0x04, 0xf5, 0x9a, 0xa6, 0x14, 0x05, 0xc0].as_slice(),
            "segment[1].length",
        ),
        (
            &[0x80, 0x00, 0x04, 0xf5, 0x9a, 0xa6, 0x16, 0x05, 0xa0],
            "segment[1].length",
        ),
        (
            &[0x80, 0x00, 0x04, 0xf5, 0x9a, 0xa6, 0x16, 0x05, 0x84, 0x60],
            "segment[2].length",
        ),
    ] {
        let (_, t) = rejected(PVC, bytes);
        let n = t.find_by_path(path).unwrap();
        assert_eq!(n.status, NodeStatus::Invalid);
        assert_eq!(t.diagnostics[0].node_id, n.id);
    }
}

#[test]
fn pvc_fixed_grids_only_read_signalled_ids_and_reuse_the_last_slot() {
    for (bytes, count) in [
        (
            &[
                0x80, 0x00, 0x04, 0xf5, 0x9a, 0xa6, 0x18, 0x0b, 0xea, 0x00, 0x00,
            ]
            .as_slice(),
            2,
        ),
        (
            &[
                0x80, 0x00, 0x04, 0xf5, 0x9a, 0xa6, 0x1a, 0x0a, 0x7a, 0x80, 0x00,
            ]
            .as_slice(),
            4,
        ),
        (
            &[
                0x80, 0x00, 0x04, 0xf5, 0x9a, 0xa6, 0x1c, 0x0a, 0x07, 0xa8, 0x00,
            ]
            .as_slice(),
            8,
        ),
        (
            &[
                0x80, 0x00, 0x04, 0xf5, 0x9a, 0xa6, 0x1e, 0x0a, 0x00, 0x07, 0xa8, 0x00,
            ]
            .as_slice(),
            16,
        ),
    ] {
        let (frame, t) = checked(PVC, bytes);
        let p = pvc(&frame);
        assert_eq!(p.segments().len(), count);
        assert!(t.find_by_path("segment[0].grid_info").is_none());
        let mut expected = [Some(5); 16];
        expected[16 - 16 / count..].fill(Some(117));
        assert_eq!(p.ids(), expected);
        let (next, t) = after(PVC, &frame, &[0x00, 0x00, 0x01, 0x00, 0x00, 0x80, 0x00]);
        assert_eq!(pvc(&next).ids(), [Some(117); 16]);
        span(&t, "segment[0].reuse_pvcID", 40, 41);
        let (last, _) = after(
            PVC,
            &next,
            &[0x00, 0x00, 0x01, 0x00, 0x08, 0x43, 0x80, 0x00],
        );
        assert_eq!(
            pvc(&last).ids(),
            [
                117, 117, 117, 117, 117, 117, 117, 117, 7, 7, 7, 7, 7, 7, 7, 7
            ]
            .map(Some)
        );
    }
}

#[test]
fn pvc_distinguishes_a_missing_id_from_a_forbidden_continuation() {
    let (cold, _) = checked(
        PVC,
        &[
            0x00, 0x00, 0x03, 0x92, 0x53, 0xf9, 0x6c, 0x00, 0x42, 0x9c, 0x00,
        ],
    );
    let ids = pvc(&cold).ids();
    assert_eq!(ids[..8], [None; 8]);
    assert_eq!(ids[8..], [Some(39); 8]);
    let (previous, _) = checked(PVC, FULL);
    for (bytes, flag) in [
        (
            &[0x00, 0x00, 0x02, 0x11, 0x80, 0x04, 0x00],
            "segment[0].reuse_pvcID",
        ),
        (
            &[0x00, 0x00, 0x02, 0x11, 0x80, 0x40, 0x00],
            "segment[0].grid_info",
        ),
    ] {
        let t = rejected_after(PVC, &previous, bytes);
        let node = t.find_by_path(flag).unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(t.diagnostics[0].node_id, node.id);
    }
}

#[test]
fn an_ordinary_grid_must_resume_at_the_pvc_trailing_border() {
    let config = &[0x1b, 0x08, 0x01, 0x59, 0];
    let (previous, _) = checked(config, &[0x80, 0, 0x04, 0x16, 0x30, 0, 0x09, 0x90, 0x2c, 0]);
    let (_, tree) = after(
        config,
        &previous,
        &[0, 0, 0x02, 0, 0xb0, 0, 0x07, 0x80, 0, 0x70],
    );
    let lead = "sbr_grid[0].bs_var_bord_0";
    span(&tree, lead, 34, 36);
    // FIXFIX commits to zero at the class field. A VARFIX leading
    // offset is only known after consuming the next two bits.
    for (bytes, path, bit) in [
        (
            [0, 0, 0x02, 0, 0, 0, 0x3c, 0, 0x03, 0x80].as_slice(),
            "sbr_grid[0].bs_frame_class",
            32,
        ),
        (&[0, 0, 0x02, 0, 0x90, 0, 0x07, 0x80, 0, 0x70], lead, 34),
    ] {
        let t = rejected_after(config, &previous, bytes);
        let node = t.find_by_path(path).unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(t.diagnostics[0].node_id, node.id);
        span(&t, path, bit, bit + 2);
    }
}

#[test]
fn pvc_sine_position_has_a_separate_presence_flag_and_no_start_code() {
    for (data, pos) in [
        (
            &[
                0x80, 0x00, 0x04, 0xf5, 0x9a, 0xa6, 0x10, 0x10, 0x00, 0x68, 0x02,
            ]
            .as_slice(),
            None,
        ),
        (
            &[
                0x80, 0x00, 0x04, 0xf5, 0x9a, 0xa6, 0x10, 0x10, 0x00, 0x68, 0x03, 0x18,
            ]
            .as_slice(),
            Some(3),
        ),
        (
            &[
                0x80, 0x00, 0x04, 0xf5, 0x9a, 0xa6, 0x10, 0x10, 0x00, 0x68, 0x03, 0x80,
            ]
            .as_slice(),
            Some(16),
        ),
        (
            &[
                0x80, 0x00, 0x04, 0xf5, 0x9a, 0xa6, 0x10, 0x10, 0x00, 0x68, 0x03, 0xf8,
            ]
            .as_slice(),
            Some(31),
        ),
    ] {
        let (frame, t) = checked(PVC, data);
        let sinusoid = payload(&frame).sinusoids[0].as_ref().unwrap();
        assert_eq!(sinusoid.bs_sinusoidal_position, pos);
        span(&t, "bs_sinusoidal_position_flag", 87, 88);
        if pos.is_some() {
            span(&t, "bs_sinusoidal_position", 88, 93);
        } else {
            assert!(t.find_by_path("bs_sinusoidal_position").is_none());
        }
    }
    let (_, t) = rejected(
        PVC,
        &[
            0x80, 0x00, 0x04, 0xf5, 0x9a, 0xa6, 0x10, 0x10, 0x00, 0x68, 0x03, 0x88,
        ],
    );
    let n = t.find_by_path("bs_sinusoidal_position").unwrap();
    assert_eq!(n.status, NodeStatus::Invalid);
    assert_eq!(t.diagnostics[0].node_id, n.id);
}

#[test]
fn a_complete_sbr_element_resumes_the_configured_slot_walk() {
    let (frame, t) = checked(&[0x1b, 8, 0x85, 0x59, 0x30, 0], FIRST);
    assert_eq!(frame.end, FrameEnd::Aligned);
    assert_eq!(frame.elements.len(), 2);
    assert_eq!(frame.elements[0].bits(), 1..74);
    assert_eq!(frame.elements[1].bits(), 74..75);
    assert!(extension_at(&frame, 1).data.is_none());
    span(&t, "element[1].extension.usac_ext_element_present", 74, 75);
    span(&t, "byte_alignment", 75, 80);
}
