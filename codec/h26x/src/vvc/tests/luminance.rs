use super::*;

// VTM 24.0, P3-D65 at 1000/0.0001 cd/m². The last 32 bits include an EPB.
const MDCV: &[u8] = &[
    137, 24, 0x33, 0xc2, 0x86, 0xc4, 0x1d, 0x4c, 0x0b, 0xb8, 0x84, 0xd0, 0x3e, 0x80, 0x3d, 0x13,
    0x40, 0x42, 0, 0x98, 0x96, 0x80, 0, 0, 3, 0, 1, 0x80,
];
const CLLI: &[u8] = &[144, 4, 3, 0xe8, 1, 0x90];
const AVE: &[u8] = &[148, 8, 0, 1, 0x86, 0xa0, 0x3d, 0x13, 0x40, 0x42];

#[test]
fn vtm_mastering_display_retains_physical_coordinates_and_component_order() {
    let (m, tree) = valid(Prefix, MDCV);
    let (header, offset, ..) = m.layer_payloads(0).next().unwrap();
    let display = m.mastering_display_at(header, offset).unwrap();
    assert_eq!(
        display.display_primaries.map(|p| p.h274_xy()),
        [
            (Some(13250), Some(34500)),
            (Some(7500), Some(3000)),
            (Some(34000), Some(16000))
        ]
    );
    assert_eq!(display.h274_white_point(), (Some(15635), Some(16450)));
    assert_eq!(display.h274_luminance(), (Some(1), Some(10_000_000)));
    assert_eq!(tree.ebsp_escapes, [24]);
    let min = node(&tree, "min_display_mastering_luminance");
    assert_eq!(min.span.byte_range(), 22..27);
    assert_eq!(min.span.effective_bits, 32);
    assert_eq!(
        tree.node_at_bit(BitPos::new(24, 0)),
        BitHit::EmulationPreventionByte {
            byte: 24,
            enclosing_node: Some(min.id)
        }
    );
    assert_eq!(tree.node_at_bit(BitPos::new(26, 7)), BitHit::Node(min.id));
    let first = node(&tree, "display_primaries[0].display_primaries_x");
    assert_eq!(first.span.byte_range(), 2..4);
    assert_eq!(first.value, SyntaxValue::UInt(13250));
}

fn with_bounds(max: u32, min: u32) -> Vec<u8> {
    let mut raw = vec![137, 24];
    for code in [4_u16, 5, 37_000, 42_000, 37_001, 42_001, 5, 50_000] {
        raw.extend(code.to_be_bytes());
    }
    raw.extend(max.to_be_bytes());
    raw.extend(min.to_be_bytes());
    raw.extend(CLLI);
    raw.push(0x80);
    rbsp_vec_to_ebsp_bytes(raw).to_vec()
}

#[test]
fn unspecified_codes_are_local_to_their_coordinate_or_bound() {
    for (max, min, expected) in [
        (50_000, 49_999, (Some(49_999), Some(50_000))),
        (100_000_000, 50_000, (Some(50_000), Some(100_000_000))),
        (49_999, 50_000, (Some(50_000), None)),
        (100_000_001, 50_001, (None, None)),
        (50_000, 0, (None, Some(50_000))),
    ] {
        let (m, _) = valid(Prefix, &with_bounds(max, min));
        let display = m.mastering_display_at(m.messages[0].header, 2).unwrap();
        assert_eq!(display.h274_luminance(), expected);
        assert_eq!(display.max_display_mastering_luminance, max);
        assert_eq!(display.min_display_mastering_luminance, min);
        assert_eq!(
            display.display_primaries.map(|p| p.h274_xy()),
            [(None, Some(5)), (Some(37_000), Some(42_000)), (None, None)]
        );
        assert_eq!(display.h274_white_point(), (Some(5), None));
        assert_eq!(display.white_point_y, 50_000);
    }
    for (cll, fall, expected) in [
        (0, 1, (None, Some(1))),
        (1, 0, (Some(1), None)),
        (1, 2, (Some(1), Some(2))),
    ] {
        let raw = rbsp_vec_to_ebsp_bytes(vec![144, 4, 0, cll, 0, fall, 0x80]);
        let (m, _) = valid(Prefix, &raw);
        assert_eq!(
            m.content_light_at(m.messages[0].header, 2)
                .unwrap()
                .upper_bounds(),
            expected
        );
    }
}

#[test]
fn forbidden_pair_is_local_to_vvc_and_does_not_consume_the_next_message() {
    let bytes = with_bounds(50_000, 50_000);
    let report = inspect(Prefix, &bytes);
    let m = report.parsed.unwrap();
    assert!(matches!(
        codec(&m, 0),
        VvcSeiPayload::Invalid(VvcSeiIssue::Invalid(_))
    ));
    assert!(m.mastering_display_at(m.messages[0].header, 2).is_none());
    let min = node(&report.tree, "min_display_mastering_luminance");
    assert_eq!(min.status, NodeStatus::Invalid);
    assert_eq!(min.span.byte_range(), 22..26);
    assert_eq!(
        node(&report.tree, "max_display_mastering_luminance").status,
        NodeStatus::Ok
    );
    assert_eq!(
        m.content_light_at(m.messages[1].header, 28)
            .unwrap()
            .upper_bounds(),
        (Some(1000), Some(400))
    );
    let legacy = crate::decode_sei_with(&bytes, |_, _| Ok(crate::SeiSyntax::<()>::Opaque)).unwrap();
    assert!(matches!(
        legacy.messages[0].data,
        SeiData::MasteringDisplay(_)
    ));
    let (suffix, _) = valid(Suffix, &bytes);
    assert!(
        suffix
            .messages
            .iter()
            .all(|m| matches!(m.data, SeiData::Opaque))
    );
    assert!(
        suffix
            .mastering_display_at(m.messages[0].header, 2)
            .is_none()
    );
}

#[test]
fn nested_light_messages_survive_omission_with_original_offsets_and_budget() {
    let mut raw = [42, 1, 0x55].repeat(MAX_SEI_MESSAGES);
    let start = raw.len() as u32 + 5;
    raw.extend([133, 43, 0x2c]); // all layers, three nested messages
    raw.extend(&MDCV[..24]);
    raw.extend([0, 1]);
    raw.extend(CLLI);
    raw.extend(AVE);
    raw.push(0x80);
    let m = plain(Prefix, &rbsp_vec_to_ebsp_bytes(raw)).unwrap();
    let mut layers = m.layer_payloads(2);
    let (display, d, mask, _) = layers.next().unwrap();
    assert_eq!((d, mask), (start, u64::MAX << 2));
    let (content, c, ..) = layers.next().unwrap();
    let (ambient, a, ..) = layers.next().unwrap();
    assert_eq!((c, a), (start + 26, start + 32));
    assert_eq!(
        m.mastering_display_at(display, d).unwrap().h274_luminance(),
        (Some(1), Some(10_000_000))
    );
    assert_eq!(
        m.content_light_at(content, c).unwrap().upper_bounds(),
        (Some(1000), Some(400))
    );
    assert_eq!(
        m.ambient_viewing_at(ambient, a)
            .unwrap()
            .ambient_illuminance,
        100_000
    );
    assert!(m.content_light_at(content, d).is_none());
    assert!(m.ambient_viewing_at(display, a).is_none());
    assert_eq!(m.omitted_arrays.len(), 1);
    assert_eq!(m.omitted_picture_signals.len(), 2);
    assert_eq!(
        m.retained_heap_bytes(),
        buffer_bytes(&m.messages)
            + buffer_bytes(&m.omitted_arrays)
            + buffer_bytes(&m.omitted_picture_signals)
            + buffer_bytes(&m.omitted_pu_payloads)
            + m.omitted_targets.as_ref().unwrap().heap_bytes()
    );
}
