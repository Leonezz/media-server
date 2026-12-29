use super::*;

// Three different 64×64 moving patterns, encoded independently by JM 19.
// Combined as separate planes before the JM decoder produced the goldens.
// Each sequence carries an IDR, a P picture and two reordered B pictures.
const SEQUENCES: [(&[u8], [u64; 3]); 2] = [
    (
        include_bytes!("../../../tests/fixtures/separate-cavlc.264"),
        [0x64af0463d1732a13, 0x51eefbf597c33e13, 0xa48a16a159b55d1e],
    ),
    (
        include_bytes!("../../../tests/fixtures/separate-cabac.264"),
        [0xa3457d3131225186, 0xc64a9ef5e7f4edac, 0xbcd98a0a8a85ff31],
    ),
];

#[test]
fn interleaved_colour_planes_use_independent_reference_pictures() {
    for (bytes, expected) in SEQUENCES {
        let mut decoder = Decoder::default();
        let mut order = Vec::new();
        let mut pictures = BTreeMap::new();
        let units = stream(Bytes::from_static(bytes));
        assert_eq!(units.len(), 4);
        for (id, unit) in units.iter().enumerate() {
            let mut slices = unit.slices();
            assert_eq!(slices.len(), 3);
            slices.rotate_right((id + 1) % 3);
            assert!(check_picture_configuration(slices.iter().copied()).unwrap());
            assert!(matches!(
                check_picture_configuration(slices[..2].iter().copied()),
                Err(DecodeError::Header(_))
            ));
            let frame = decoder
                .decode(id as u32, &slices, Capture::default(), || false)
                .unwrap();
            order.extend(frame.ready);
            pictures.insert(frame.id, frame.pixels);
        }
        order.extend(decoder.drain());
        assert_eq!(visible_hashes(order, pictures), expected);
    }
}

const SINGLE: &[u8] = include_bytes!("../../../tests/fixtures/separate-one.264");
const ROWS: &[u8] = include_bytes!("../../../tests/fixtures/separate-rows.264");
const MATRIX: &[u8] = include_bytes!("../../../tests/fixtures/separate-matrix.264");
const MBAFF: &[u8] = include_bytes!("../../../tests/fixtures/separate-mbaff.264");

#[test]
fn coding_processes_own_their_quantization_motion_and_filter_history() {
    // SINGLE has three first_mb_in_slice=0 values in one map unit. MATRIX
    // selects different 4x4 and 8x8 scaling lists. For mixed MBAFF the
    // expected rows come from each of the three original monochrome JM
    // decodes. A joint post-filter weave would use the wrong field flags.
    for (bytes, expected) in [
        (
            SINGLE,
            [0x26a9f6aa13b038b8, 0xbbd2c08c62b0f373, 0x22e2776d3e1119f4],
        ),
        (
            MATRIX,
            [0xb3b2b6db1095c875, 0x535cc938dd783f13, 0x312cb9dff495f681],
        ),
        (
            ROWS,
            [0x7d137f795fcabf73, 0x534e6723a5a55795, 0x349aa3cc69620571],
        ),
        (
            MBAFF,
            [0x42fa165eea2efb11, 0x11ba351ea6b82559, 0x97ec1674823964a8],
        ),
    ] {
        let mut decoder = Decoder::default();
        let mut order = Vec::new();
        let mut pictures = BTreeMap::new();
        let mut different_rows = false;
        let mut distinct_motion = false;
        for (id, unit) in stream(Bytes::from_static(bytes)).iter().enumerate() {
            let mut slices = unit.slices();
            for (i, row) in slices.as_chunks_mut::<3>().0.iter_mut().enumerate() {
                row.rotate_right((i + id + 1) % 3);
            }
            let point = if bytes == SINGLE { (8, 9) } else { (24, 37) };
            let capture = Capture {
                blocks: true,
                point: Some(point),
            };
            let observer = decoder.clone();
            let frame = decoder
                .decode(id as u32, &slices, capture, || false)
                .unwrap();
            assert_eq!(frame.observations.len(), 3);
            assert_eq!(frame.pixels.planes.len(), 3);
            for (plane, observation) in frame.observations.iter().enumerate() {
                assert_eq!(observation.colour_plane_id, Some(plane as u8));
                let blocks = observation.blocks.as_ref().unwrap();
                let sample = observation.sample.as_ref().unwrap();
                assert_eq!(sample.planes.len(), 1);
                let block = frame.pixels.geometry.macroblock_at(blocks, point).unwrap();
                assert_eq!(block.address, sample.address);
                let index = block.slice_index as usize;
                assert_eq!(frame.slices[index].colour_plane_id, Some(plane as u8));
                let y = frame.observations[0].blocks.as_ref().unwrap();
                different_rows |= y.iter().zip(blocks).any(|(a, b)| a.rows() != b.rows());
                distinct_motion |= y.iter().zip(blocks).any(|(a, b)| {
                    a.cells
                        .iter()
                        .zip(&b.cells)
                        .any(|(u, v)| u.motion != v.motion)
                });
                let report = observer
                    .clone()
                    .inspect(id as u32, &slices, index, capture, || false);
                let parsed = report.parsed.unwrap();
                assert_eq!(parsed.observations, frame.observations);
                assert_eq!(parsed.pixels, frame.pixels);
                let node = report
                    .tree
                    .find_by_path("slice_header.colour_plane_id")
                    .unwrap();
                assert_eq!(node.value, wire_codec::SyntaxValue::UInt(plane as u64));
                assert_eq!(node.span.effective_bits, 2);
                let bit = node.span.start.to_wire_bits() as usize;
                let from_bytes = (0..2).fold(0usize, |v, i| {
                    (v << 1)
                        | usize::from((slices[index].nal[(bit + i) / 8] >> (7 - (bit + i) % 8)) & 1)
                });
                assert_eq!(from_bytes, plane);
            }
            order.extend(frame.ready);
            pictures.insert(frame.id, frame.pixels);
        }
        if bytes == MBAFF {
            assert!(different_rows);
        }
        if bytes == ROWS {
            assert!(distinct_motion);
        }
        order.extend(decoder.drain());
        assert_eq!(visible_hashes(order, pictures), expected);
    }
}

#[test]
fn missing_repeated_or_reversed_plane_data_never_commits_a_picture() {
    let units = stream(Bytes::from_static(ROWS));
    let all = units[0].slices();
    assert_eq!(all.len(), 12);
    let mut overlap = all.clone();
    overlap[5] = overlap[2];
    let mut reversed = all.clone();
    reversed.swap(5, 8);
    let mut missing = all.clone();
    missing.remove(2);
    for slices in [overlap, reversed, missing, all[..11].to_vec()] {
        let mut decoder = Decoder::default();
        assert!(matches!(
            decoder.decode(0, &slices, Capture::default(), || false),
            Err(DecodeError::Header(_) | DecodeError::Invalid(_))
        ));
        assert!(decoder.drain().is_empty());
    }
    let mut decoder = Decoder::default();
    let mut calls = 0;
    assert!(matches!(
        decoder.decode(0, &all, Capture::default(), || {
            calls += 1;
            calls == 10
        }),
        Err(DecodeError::Cancelled)
    ));
    decoder
        .decode(0, &all, Capture::default(), || false)
        .unwrap();
    let second = units[1].slices();
    assert!(matches!(
        decoder.decode(1, &second[..11], Capture::default(), || false),
        Err(DecodeError::Invalid("missing macroblocks"))
    ));
    assert!(matches!(
        decoder.decode(1, &second, Capture::default(), || false),
        Err(DecodeError::Header(_))
    ));
}

#[test]
fn a_reserved_colour_plane_identifies_the_invalid_bits() {
    let units = stream(Bytes::from_static(SINGLE));
    let mut slices = units[0].slices();
    let header = Decoder::default().inspect(0, &slices, 0, Capture::default(), || false);
    let plane = header
        .tree
        .find_by_path("slice_header.colour_plane_id")
        .unwrap()
        .span;
    let mut corrupt = slices[0].nal.to_vec();
    for i in plane.start.to_wire_bits()..plane.end.to_wire_bits() {
        corrupt[i as usize / 8] |= 1 << (7 - i % 8);
    }
    slices[0].nal = &corrupt;
    let report = Decoder::default().inspect(0, &slices, 0, Capture::default(), || false);
    assert!(matches!(report.parsed, Err(DecodeError::Header(_))));
    assert_eq!(
        report
            .tree
            .find_by_path("slice_header.colour_plane_id")
            .unwrap()
            .span,
        plane
    );
    assert!(matches!(
        Decoder::default().decode(0, &slices, Capture::default(), || false),
        Err(DecodeError::Header(_))
    ));
}
