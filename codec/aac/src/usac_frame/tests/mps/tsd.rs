use super::*;

const SLOTS_32: &[u8] = &[0x1b, 0x10, 0x24, 0x59, 0x22, 0x30, 4];
const SLOTS_64: &[u8] = &[0x1c, 0x10, 0x24, 0x59, 0x22, 0x30, 4];
const THREE: &[u8] = &[
    0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x12, 0x8d, 0x31, 0xec,
];

fn tsd(frame: &UsacFrame) -> &TsdData {
    let Some(MpsTemporal::TransientSteering(data)) = &spatial(frame).temporal else {
        panic!("missing transient steering")
    };
    data
}

#[test]
fn coded_positions_are_decoded_backwards_but_phases_follow_time_order() {
    // C(2,1) + C(7,2) + C(31,3) = 4518.
    let (frame, t) = checked(SLOTS_32, THREE);
    let data = tsd(&frame);
    assert_eq!(data.bs_tsd_coded_pos, 4518);
    assert_eq!(
        data.transients
            .iter()
            .map(|x| (x.slot, x.bs_tsd_tr_phase_data))
            .collect::<Vec<_>>(),
        [
            (2, TsdPhase::QuarterPi),
            (7, TsdPhase::SevenQuarterPi),
            (31, TsdPhase::ThreeQuarterPi)
        ]
    );
    span(&t, "bs_tsd_enable", 99, 100);
    span(&t, "bs_tsd_num_tr_slots", 100, 104);
    span(&t, "bs_tsd_coded_pos", 104, 117);
    for (i, slot) in [2, 7, 31].into_iter().enumerate() {
        let pos = t
            .find_by_path(&format!("transients[{i}].time_slot"))
            .unwrap();
        assert_eq!(pos.value, wire_codec::SyntaxValue::UInt(slot));
        assert_eq!(pos.span.start, pos.span.end);
        span(
            &t,
            &format!("transients[{i}].bs_tsd_tr_phase_data"),
            117 + 3 * i,
            120 + 3 * i,
        );
    }
}

#[test]
fn sixty_one_bit_word_uses_the_last_thirty_two_slots_without_overflow() {
    // Last distinct pattern for C(64,32), phases 0..7 in four cycles.
    let (frame, t) = checked(
        SLOTS_64,
        &[
            0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1f, 0xe5,
            0xbb, 0x27, 0xc9, 0x3e, 0xc1, 0x09, 0x14, 0x14, 0xe5, 0xdc, 0x14, 0xe5, 0xdc, 0x14,
            0xe5, 0xdc, 0x14, 0xe5, 0xdc,
        ],
    );
    let data = tsd(&frame);
    assert_eq!(data.bs_tsd_coded_pos, 1_832_624_140_942_590_533);
    assert_eq!(data.transients.len(), 32);
    for (i, x) in data.transients.iter().enumerate() {
        assert_eq!(x.slot as usize, i + 32);
        assert_eq!(u8::from(x.bs_tsd_tr_phase_data) as usize, i % 8);
    }
    span(&t, "bs_tsd_num_tr_slots", 100, 105);
    span(&t, "bs_tsd_coded_pos", 105, 166);
    span(&t, "transients[31].bs_tsd_tr_phase_data", 259, 262);
    assert!(TsdPhase::try_from(8).is_err());
}

#[test]
fn a_spare_position_word_retains_its_raw_rank_and_still_consumes_both_phases() {
    // Table 61 signals 9 bits for 496 distinct patterns. Section 7.11.2.4
    // selects the two highest slots for the all-ones word.
    let (frame, t) = checked(
        SLOTS_32,
        &[
            0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x11, 0xff,
            0xbc,
        ],
    );
    let data = tsd(&frame);
    assert_eq!(data.bs_tsd_coded_pos, 511);
    assert_eq!(data.transients[0].slot, 30);
    assert_eq!(data.transients[1].slot, 31);
    span(&t, "transients[1].bs_tsd_tr_phase_data", 116, 119);
    let (frame, t) = checked(
        SLOTS_64,
        &[
            0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x7f,
            0x00,
        ],
    );
    assert_eq!(tsd(&frame).transients[0].slot, 63);
    span(&t, "bs_tsd_coded_pos", 105, 111);
}

#[test]
fn disabled_tsd_leaves_the_next_bit_to_the_following_extension() {
    let (frame, t) = checked(
        &[0x1b, 0x10, 0xa4, 0x59, 0x22, 0x30, 5, 0x80, 0],
        &[
            0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x08, 0x06,
            0x94,
        ],
    );
    assert!(spatial(&frame).temporal.is_none());
    assert!(t.find_by_path("bs_tsd_num_tr_slots").is_none());
    span(&t, "bs_tsd_enable", 99, 100);
    span(&t, "usac_ext_element_present", 100, 101);
    assert_eq!(
        extension_at(&frame, 1).data.as_ref().unwrap().payload,
        Payload::Fill(110..118)
    );
}

#[test]
fn incomplete_steering_keeps_the_position_or_phase_as_the_failing_field() {
    for (size, path) in [
        (13, "bs_tsd_coded_pos"),
        (14, "bs_tsd_coded_pos"),
        (15, "transients[1].bs_tsd_tr_phase_data"),
    ] {
        let (_, t) = rejected(SLOTS_32, &THREE[..size]);
        let n = t.find_by_path(path).unwrap();
        assert_eq!(n.status, NodeStatus::Truncated);
        assert_eq!(t.diagnostics[0].node_id, n.id);
    }
}

#[test]
fn zero_rank_reaches_slot_zero_and_leaves_an_unaligned_fill_after_the_last_phase() {
    // 8:3 SBR, rank zero. The first three slots are all selected.
    let (frame, t) = checked(
        &[0x1a, 0x10, 0xa4, 0x59, 0x22, 0x30, 5, 0x80, 0],
        &[
            0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x12, 0x00,
            0x01, 0x5e, 0x01, 0xa5,
        ],
    );
    let data = tsd(&frame);
    assert_eq!(data.bs_tsd_coded_pos, 0);
    assert_eq!(
        data.transients.iter().map(|s| s.slot).collect::<Vec<_>>(),
        [0, 1, 2]
    );
    let first = t
        .find_by_path("transients[0].bs_tsd_tr_phase_data")
        .unwrap();
    assert_eq!(first.value_info().unwrap().label, "π/4");
    span(&t, "transients[2].bs_tsd_tr_phase_data", 123, 126);
    span(&t, "usac_ext_element_present", 126, 127);
    assert_eq!(
        extension_at(&frame, 1).data.as_ref().unwrap().payload,
        Payload::Fill(136..144)
    );
}

#[test]
fn full_width_spare_word_and_a_short_count_stay_in_their_own_fields() {
    let mut bytes = [0; 33];
    bytes[0] = 0x80;
    bytes[5] = 1;
    bytes[6] = 0xa0;
    bytes[12] = 0x1f;
    // The last count bit and 61 position bits cross eight bytes.
    bytes[13..20].fill(0xff);
    bytes[20] = 0xfc;
    let (frame, t) = checked(SLOTS_64, &bytes);
    assert_eq!(tsd(&frame).bs_tsd_coded_pos, (1u64 << 61) - 1);
    assert_eq!(tsd(&frame).transients[0].slot, 32);
    span(&t, "bs_tsd_coded_pos", 105, 166);
    let (_, t) = rejected(SLOTS_64, &bytes[..13]);
    let n = t.find_by_path("bs_tsd_num_tr_slots").unwrap();
    assert_eq!(n.status, NodeStatus::Truncated);
    assert_eq!(t.diagnostics[0].node_id, n.id);
}
