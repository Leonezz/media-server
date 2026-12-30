use super::*;

// Independent 64×64 Baseline IPP sequences encoded and decoded by JM 19.
// All seven maps use the same moving pattern and deblock across slices.
const GROUPS: [(&[u8], [u64; 3]); 7] = [
    (
        include_bytes!("../../../tests/fixtures/fmo-0.264"),
        [0xf3fdd5f84fde9624, 0xfa9207f1259d9b08, 0x19965a29e12aaccd],
    ),
    (
        include_bytes!("../../../tests/fixtures/fmo-1.264"),
        [0xc44a1d0246f8ff8a, 0x12f056d947a50db9, 0xef7413c7171a19ff],
    ),
    (
        include_bytes!("../../../tests/fixtures/fmo-2.264"),
        [0x2e34cf358a9515a1, 0xe7662c8c6771df4c, 0x5012f8fc04493d4a],
    ),
    (
        include_bytes!("../../../tests/fixtures/fmo-3.264"),
        [0x625c1ad5ec4d126e, 0x031d160978111887, 0x7d4be3d23d4e6f77],
    ),
    (
        include_bytes!("../../../tests/fixtures/fmo-4.264"),
        [0x981bd8147ac98ba8, 0x3260cc6676df7a83, 0x65685c03e67cc267],
    ),
    (
        include_bytes!("../../../tests/fixtures/fmo-5.264"),
        [0x86b5ca5fbca9e687, 0x8f1427abe6594d20, 0xe6bb97de8a7e6626],
    ),
    (
        include_bytes!("../../../tests/fixtures/fmo-6.264"),
        [0xf03074983e77340a, 0xa99e28fa6b0bb8f6, 0xd5fbd5fe7af87dc4],
    ),
];

#[test]
fn fmo_full_planes_and_slice_addresses_survive_arbitrary_slice_order() {
    for (ty, (bytes, expected)) in GROUPS.into_iter().enumerate() {
        let mut decoder = Decoder::default();
        let mut reverse = Decoder::default();
        let mut order = Vec::new();
        let mut pictures = BTreeMap::new();
        for (i, unit) in stream(Bytes::from_static(bytes)).iter().enumerate() {
            let mut slices = unit.slices();
            assert!(slices.len() >= 2);
            for &s in &slices {
                s.check_configuration().unwrap();
            }
            let capture = Capture {
                blocks: true,
                point: Some((50, 52)),
            };
            let frame = decoder
                .decode(i as u32, &slices, capture, || false)
                .unwrap();
            let blocks = frame.observations[0].blocks.as_ref().unwrap();
            assert_eq!(blocks.len(), 16);
            for (j, info) in frame.slices.iter().enumerate() {
                let mut addresses = blocks
                    .iter()
                    .filter(|m| m.slice_index == j as u32)
                    .map(|m| m.address);
                assert_eq!(addresses.next(), Some(info.first_mb));
                assert_eq!(addresses.count() + 1, info.macroblocks as usize);
            }
            slices.reverse();
            assert!(check_picture_configuration(slices.iter().copied()).unwrap());
            let report = reverse.inspect(i as u32, &slices, slices.len() - 1, capture, || false);
            let other = report.parsed.unwrap();
            assert_eq!(frame.pixels, other.pixels);
            let cycle = report
                .tree
                .find_by_path("slice_header.slice_group_change_cycle");
            if (3..=5).contains(&ty) {
                let cycle = cycle.unwrap();
                assert_eq!(cycle.value, wire_codec::SyntaxValue::UInt(1));
                assert_eq!(cycle.span.effective_bits, 2);
            } else {
                assert!(cycle.is_none());
            }
            order.extend(frame.ready);
            pictures.insert(frame.id, frame.pixels);
        }
        order.extend(decoder.drain());
        assert_eq!(order.len(), 3);
        assert_eq!(visible_hashes(order, pictures), expected, "map {ty}");
    }
}

#[test]
fn fmo_cycle_changes_overlap_and_missing_groups_cannot_publish_pixels() {
    let units = stream(Bytes::from_static(GROUPS[3].0));
    let slices = units[0].slices();
    assert_eq!(slices.len(), 2);
    let mut decoder = Decoder::default();
    let report = Decoder::default().inspect(0, &slices, 1, Capture::default(), || false);
    report.parsed.unwrap();
    let node = report
        .tree
        .find_by_path("slice_header.slice_group_change_cycle")
        .unwrap();
    let mut changed = slices[1].nal.to_vec();
    let bit = node.span.end.to_wire_bits() as usize - 1;
    changed[bit / 8] ^= 0x80 >> (bit % 8);
    let mut altered = slices.clone();
    altered[1].nal = &changed;
    assert_eq!(
        altered[1]
            .parameters
            .parse_slice(&changed)
            .unwrap()
            .0
            .slice_group_change_cycle,
        Some(0)
    );
    assert!(matches!(
        decoder.decode(0, &altered, Capture::default(), || false),
        Err(DecodeError::Header(_))
    ));
    assert!(matches!(
        decoder.decode(0, &[slices[1]], Capture::default(), || false),
        Err(DecodeError::Invalid("missing macroblocks"))
    ));
    let mut duplicate = slices.clone();
    duplicate.push(slices[0]);
    assert!(matches!(
        decoder.decode(0, &duplicate, Capture::default(), || false),
        Err(DecodeError::Invalid("overlapping slices"))
    ));
    let mut checks = 0;
    assert!(matches!(
        decoder.decode(0, &slices, Capture::default(), || {
            checks += 1;
            checks == 5
        }),
        Err(DecodeError::Cancelled)
    ));
    assert!(decoder.drain().is_empty());
    let actual = decoder
        .decode(0, &slices, Capture::default(), || false)
        .unwrap();
    let expected = Decoder::default()
        .decode(0, &slices, Capture::default(), || false)
        .unwrap();
    assert_eq!(actual.pixels, expected.pixels);
}
