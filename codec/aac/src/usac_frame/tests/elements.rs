use super::*;

// Dual mono with an interleaved fill and trailing UniDRC.
const INTERLEAVED: &[u8] = &[0x19, 0x41, 0x86, 0x00, 0x06, 0x80, 0x00];
const FIRST: &[u8] = &[
    0x8c, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x01, 0x52, 0x80, 0x0a, 0xe0, 0x1a, 0xc0,
];
const NEXT: &[u8] = &[
    0x0c, 0x80, 0x17, 0xd1, 0x70, 0x2b, 0x80, 0x40, 0x09, 0xd4, 0x80, 0x4f, 0x00,
];

fn coefficients(frame: &UsacFrame, index: usize) -> [i32; 4] {
    let FrameElement::Channel {
        core:
            CorePrefix {
                element: CoreElement::Single(ChannelPrefix::FrequencyDomain(fd)),
                ..
            },
        ..
    } = &frame.elements[index]
    else {
        panic!("expected an SCE")
    };
    let Spectrum::Decoded(w) = &fd.fd_channel_stream.ac_spectral_data.spectrum else {
        panic!("missing spectrum")
    };
    let mut values = w[0].coefficients();
    std::array::from_fn(|_| values.next().unwrap())
}

#[test]
fn extension_presence_does_not_move_channel_histories() {
    let (first, tree) = checked(INTERLEAVED, FIRST);
    assert_eq!(first.end, FrameEnd::Aligned);
    assert_eq!(first.elements.len(), 4);
    assert_eq!(coefficients(&first, 0), [-13, 5, 0, 2]);
    assert_eq!(coefficients(&first, 2), [0, 0, 1, 0]);
    assert_eq!(first.elements[0].bits(), 1..47);
    assert_eq!(first.elements[1].bits(), 47..73);
    assert_eq!(first.elements[2].bits(), 73..99);
    assert_eq!(first.elements[3].bits(), 99..100);
    // One recommended fill octet (A5) and one zero octet.
    let data = extension_at(&first, 1).data.as_ref().unwrap();
    assert_eq!(data.payload, Payload::Fill(57..73));
    assert!(extension_at(&first, 3).data.is_none());
    span(&tree, "element[1].extension.data.fill_byte", 57, 73);
    span(
        &tree,
        "element[2].core.fd_channel_stream.global_gain",
        75,
        83,
    );
    span(&tree, "byte_alignment", 100, 104);
    assert_eq!(tree.coverage().opaque_ranges, 0);

    let (next, tree) = after(INTERLEAVED, &first, NEXT);
    assert_eq!(next.end, FrameEnd::Aligned);
    assert_eq!(coefficients(&next, 0), [0, 1, -3, 0]);
    assert_eq!(coefficients(&next, 2), [-2, 3, 0, -1]);
    assert!(extension_at(&next, 1).data.is_none());
    let data = extension_at(&next, 3).data.as_ref().unwrap();
    assert_eq!(data.payload, Payload::Segment(90..98));
    span(
        &tree,
        "element[1].extension.usac_ext_element_present",
        38,
        39,
    );
    span(
        &tree,
        "element[3].extension.data.usac_ext_element_segment_data",
        90,
        98,
    );
    assert_eq!(tree.coverage().opaque_ranges, 1);
}

#[test]
fn missing_history_stops_at_the_first_unresolved_slot() {
    let (cold, tree) = checked(INTERLEAVED, NEXT);
    assert_eq!(cold.end, FrameEnd::NeedsPreviousWindow);
    assert_eq!(cold.elements.len(), 1);
    assert_eq!(cold.tail(), 21..104);
    span(&tree, "coded_data", 21, 104);
    assert!(tree.find_by_path("element[1]").is_none());

    // A reset in slot 0 locates slot 2 without giving it a model.
    let (left, _) = checked(
        INTERLEAVED,
        &[
            0x0c, 0x80, 0x18, 0x24, 0xf1, 0xb6, 0x0a, 0xe0, 0x10, 0x02, 0x75, 0x00,
        ],
    );
    assert_eq!(left.end, FrameEnd::NeedsPreviousWindow);
    assert_eq!(left.elements.len(), 3);
    assert_eq!(coefficients(&left, 0), [-13, 5, 0, 2]);
    let (next, tree) = after(INTERLEAVED, &left, NEXT);
    assert_eq!(next.end, FrameEnd::NeedsPreviousWindow);
    assert_eq!(coefficients(&next, 0), [0, 1, -3, 0]);
    span(&tree, "coded_data", 59, 104);
    assert!(tree.find_by_path("element[3]").is_none());
}

#[test]
fn an_incompatible_layout_invalidates_even_matching_leading_slots() {
    // The same first SCE appears in each layout. Changes at the end
    // disprove continuity even when slot 0 alone would decode cleanly.
    let (adjacent, _) = checked(
        &[0x19, 0x40, 0x80, 0x00],
        &[0x8c, 0x80, 0x10, 0x49, 0xe3, 0x6c, 0x2b, 0x80, 0x6b, 0x00],
    );
    let fill = &[0x19, 0x08, 0x86, 0x00, 0x00];
    let (mono, _) = checked(MONO, &[0x8c, 0x80, 0x10, 0x49, 0xe3, 0x6c]);
    for (config, prior, input) in [
        (fill.as_slice(), &adjacent, &NEXT[..5]),
        (MONO, &adjacent, &NEXT[..5]),
        (INTERLEAVED, &mono, NEXT),
        (INTERLEAVED, &adjacent, NEXT),
    ] {
        let (next, tree) = after(config, prior, input);
        assert_eq!(next.end, FrameEnd::NeedsPreviousWindow);
        span(&tree, "coded_data", 21, input.len() * 8);
    }
}

#[test]
fn a_pre_roll_child_can_seed_both_slots_on_its_own_byte_grid() {
    let config = &[0x19, 0x41, 0x66, 0x00, 0x00];
    let (frame, tree) = checked(
        config,
        &[
            0x41, 0xa0, 0x20, 0x01, 0x50, 0xc8, 0x01, 0x04, 0x9e, 0x36, 0xc2, 0xb8, 0x06, 0xb0,
            0x03, 0x20, 0x05, 0xf4, 0x5c, 0x15, 0xc0, 0x20, 0x04, 0xea, 0x00,
        ],
    );
    let child = &pre_roll(&frame).access_units[0];
    assert_eq!(child.bits, 35..115);
    assert_eq!(child.tail(), 109..115);
    assert_eq!(coefficients(child, 1), [-13, 5, 0, 2]);
    assert_eq!(coefficients(child, 2), [0, 0, 1, 0]);
    assert_eq!(coefficients(&frame, 1), [0, 1, -3, 0]);
    assert_eq!(coefficients(&frame, 2), [-2, 3, 0, -1]);
    span(&tree, "frame[0].access_unit.byte_alignment", 109, 115);
    span(&tree, "bits.byte_alignment", 193, 200);
    let (err, tree) = rejected(
        config,
        &[
            0xc1, 0xe0, 0x20, 0x01, 0x90, 0xc8, 0x01, 0x04, 0x9e, 0x36, 0xc2, 0xb8, 0x06, 0xb0,
            0x00, 0x00, 0x03, 0x20, 0x04, 0x12, 0x78, 0xdb, 0x0a, 0xe0, 0x1a, 0xc0,
        ],
    );
    assert!(matches!(
        err,
        AACCodecError::Wire(WireCodecError::TrailingBits(16))
    ));
    assert!(tree.find_by_path("bits.element[1]").is_none());
}

#[test]
fn absent_and_empty_final_fill_have_different_boundaries() {
    let config = &[0x19, 0x08, 0x86, 0x00, 0x00];
    let (absent, tree) = checked(config, &[0x8c, 0x80, 0x10, 0x49, 0xe3, 0x6c]);
    assert!(extension_at(&absent, 1).data.is_none());
    assert_eq!(absent.tail(), 48..48);
    span(&tree, "usac_ext_element_present", 47, 48);
    let (empty, tree) = checked(config, &[0x8c, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x00, 0x00]);
    let data = extension_at(&empty, 1).data.as_ref().unwrap();
    assert_eq!(data.length_coding, LengthCoding::Explicit);
    assert_eq!(data.payload, Payload::Fill(57..57));
    assert!(tree.find_by_path("fill_byte").is_none());
    span(&tree, "usac_ext_element_payload_length", 49, 57);
    let (err, tree) = rejected(config, &[0x8c, 0x80, 0x10, 0x49, 0xe3, 0x6c, 0x00]);
    assert!(matches!(
        err,
        AACCodecError::Wire(WireCodecError::TrailingBytes(1))
    ));
    assert_eq!(
        tree.find_by_path("bits").unwrap().status,
        NodeStatus::Invalid
    );
}

#[test]
fn a_late_failure_is_attributed_to_its_own_element() {
    for (bytes, index, path) in [
        (&FIRST[..10], 2, "core.fd_channel_stream.global_gain"),
        (
            &[
                0x8c, 0x80, 0x10, 0x49, 0xe3, 0x6c, 0x15, 0xc0, 0x35, 0xa0, 0x3a, 0x50,
            ],
            3,
            "extension.data.usac_ext_element_segment_data",
        ),
    ] {
        let (_, tree) = rejected(INTERLEAVED, bytes);
        let bad = tree
            .find_by_path(&format!("element[{index}].{path}"))
            .unwrap();
        assert_eq!(bad.status, NodeStatus::Truncated);
        assert_eq!(bad.span.end, BitPos::from_byte(bytes.len()));
        assert_eq!(tree.diagnostics[0].node_id, bad.id);
        span(
            &tree,
            "element[0].core.fd_channel_stream.fac_data_present",
            46,
            47,
        );
        assert!(tree.find_by_path("byte_alignment").is_none());
    }
}
