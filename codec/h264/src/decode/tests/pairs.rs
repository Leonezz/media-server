//! H.264 §§6.4, 7.3.4, 8.7. Macroblock addresses follow pair order.
use super::*;

const CABAC: &[u8] = include_bytes!("../../../tests/fixtures/mbaff-frame-cabac.264");
const CAVLC: &[u8] = include_bytes!("../../../tests/fixtures/mbaff-frame-cavlc.264");

// JM 19.0 MbInterlace=3, 4:2:0 8-bit and 4:2:2 10-bit, B pictures,
// two references, QP 26. Reference reconstructions also verified with FFmpeg.
#[test]
fn frame_pairs_preserve_coding_order_in_inspect_and_raster_order_in_pixels() {
    for (bytes, cabac, hashes) in [
        (
            CAVLC,
            false,
            [0x8052e9b9b12a3e50, 0x669337f26e766e5a, 0xe17907b1e26ed128],
        ),
        (
            CABAC,
            true,
            [0x0c72e770be53e6f7, 0x34cf57819b762d14, 0x5a0d226bd65ccfb8],
        ),
    ] {
        let units = stream(Bytes::from_static(bytes));
        assert_eq!(units.len(), 7);
        let mut decoder = Decoder::default();
        let mut traced = Decoder::default();
        let mut order = Vec::new();
        let mut pictures = BTreeMap::new();
        for (i, unit) in units.iter().enumerate() {
            let slices = unit.slices();
            assert_eq!(slices.len(), 1);
            let (h, sps) = slices[0].parameters.parse_slice(slices[0].nal).unwrap();
            assert_eq!(h.field_pic_flag, Some(false));
            assert_eq!(sps.mb_adaptive_frame_field_flag, Some(true));
            slices[0].check_configuration().unwrap();
            let capture = Capture {
                blocks: true,
                point: Some((1, 17)),
            };
            let plain = decoder
                .decode(i as u32, &slices, capture, || false)
                .unwrap();
            let report = traced.inspect(i as u32, &slices, 0, capture, || false);
            let frame = report.parsed.unwrap();
            assert_eq!(frame.pixels, plain.pixels);
            assert_eq!(frame.observations[0].blocks, plain.observations[0].blocks);
            assert_eq!(frame.observations[0].sample, plain.observations[0].sample);
            assert_eq!(frame.slices[0].macroblocks, 16);
            let tree = &report.tree;
            if i == 0 {
                assert!(tree.diagnostics.is_empty());
                let flag = tree
                    .find_by_path("body.symbols.macroblock[0].mb_field_decoding_flag")
                    .unwrap();
                assert!(
                    tree.find_by_path("body.symbols.macroblock[1].mb_field_decoding_flag")
                        .is_none()
                );
                if cabac {
                    let ctx = tree
                        .find_by_path("body.symbols.macroblock[0].mb_field_decoding_flag.ctx_idx")
                        .unwrap();
                    assert_eq!(ctx.value, wire_codec::SyntaxValue::UInt(70));
                } else {
                    assert_eq!(flag.span.effective_bits, 1);
                    assert_eq!(
                        tree.find_by_path(
                            "body.symbols.macroblock[0].mb_field_decoding_flag.code_bit"
                        )
                        .unwrap()
                        .value,
                        wire_codec::SyntaxValue::Bool(false)
                    );
                }
                let origin = frame.observations[0]
                    .sample
                    .as_ref()
                    .unwrap()
                    .origin
                    .clone()
                    .unwrap();
                let first_bottom = tree.find_by_path("body.symbols.macroblock[1]").unwrap();
                assert_eq!(
                    origin,
                    first_bottom.span.start.to_wire_bits()..first_bottom.span.end.to_wire_bits()
                );
            }
            for key in ["mb_addr", "mb_origin_x", "mb_origin_y"] {
                let mut values = tree.nodes.iter().filter(|node| node.name() == key);
                for addr in 0..16 {
                    let expected = match key {
                        "mb_origin_x" => 16 * ((addr / 2) % 4),
                        "mb_origin_y" => 32 * (addr / 8) + 16 * (addr % 2),
                        _ => addr,
                    };
                    assert_eq!(
                        values.next().unwrap().value,
                        wire_codec::SyntaxValue::UInt(expected)
                    );
                }
                assert!(values.next().is_none());
            }
            order.extend(frame.ready);
            pictures.insert(frame.id, frame.pixels);
        }
        order.extend(decoder.drain());
        assert_eq!(order.len(), 7);
        assert_eq!(visible_hashes(order, pictures), hashes);
    }
}

// 48×64 x264 TFF. Only the lower half of the first pair changes.
// A second slice starts at map unit 3, and skips every pair on P frames.
#[test]
fn bottom_signals_pair_mode_after_a_skipped_top_and_skip_runs_stop_at_pair_boundaries() {
    for (bytes, y_hash) in [
        (
            include_bytes!("../../../tests/fixtures/mbaff-skip-cavlc.264").as_slice(),
            0xa4ab8d5e12e8df25,
        ),
        (
            include_bytes!("../../../tests/fixtures/mbaff-skip-cabac.264").as_slice(),
            0xd89f09a628cb6625,
        ),
    ] {
        let units = stream(Bytes::from_static(bytes));
        assert_eq!(units.len(), 5);
        let mut decoder = Decoder::default();
        let mut order = Vec::new();
        let mut pictures = BTreeMap::new();
        for (i, unit) in units.iter().enumerate() {
            let slices = unit.slices();
            assert_eq!(slices.len(), 2);
            let capture = Capture {
                blocks: true,
                point: Some((1, 1)),
            };
            let mut other = decoder.clone();
            let tail = other.inspect(i as u32, &slices, 1, capture, || false);
            let last = tail.parsed.unwrap();
            let report = decoder.inspect(i as u32, &slices, 0, capture, || false);
            let frame = report.parsed.unwrap();
            assert_eq!(frame.pixels, last.pixels);
            assert_eq!(frame.slices[1].first_mb, 6);
            assert_eq!(frame.slices[1].macroblocks, 6);
            assert_eq!(
                tail.tree
                    .find_by_path("slice_header.first_mb_in_slice")
                    .unwrap()
                    .value,
                wire_codec::SyntaxValue::UInt(3)
            );
            check_nal_coverage(&report.tree, slices[0].nal);
            check_nal_coverage(&tail.tree, slices[1].nal);
            let blocks = frame.observations[0].blocks.as_ref().unwrap();
            for (raster, addr) in [0, 2, 4, 1, 3, 5, 6, 8, 10, 7, 9, 11]
                .into_iter()
                .enumerate()
            {
                assert_eq!(blocks[raster].address, addr);
                assert_eq!(blocks[raster].slice_index, addr / 6);
            }
            if i != 0 {
                assert_eq!(blocks[0].mode, Mode::Skip);
                assert_ne!(blocks[3].mode, Mode::Skip);
                let field = |address: u32| {
                    format!("body.symbols.macroblock[{address}].mb_field_decoding_flag")
                };
                assert!(report.tree.find_by_path(&field(0)).is_none());
                assert!(report.tree.find_by_path(&field(1)).is_some());
                for mb in &blocks[6..] {
                    assert_eq!(mb.mode, Mode::Skip);
                    assert!(tail.tree.find_by_path(&field(mb.address)).is_none());
                }
            }
            order.extend(frame.ready);
            pictures.insert(frame.id, frame.pixels);
        }
        order.extend(decoder.drain());
        assert_eq!(
            visible_hashes(order, pictures),
            [y_hash, 0xfc58a88d6061cf25, 0xfc58a88d6061cf25]
        );
    }
}

// Prefixes of independent JM 19.0 MbInterlace=1 streams. The first
// macroblock is explicitly field coded in both entropy modes.
#[test]
fn truncated_field_pair_does_not_publish_a_picture_or_keep_stale_references() {
    let key = stream(Bytes::from_static(CABAC));
    for (pps, nal) in [
        (
            0xd9,
            &[
                0x65, 0x88, 0x82, 0x08, 0x2f, 0xed, 0xc1, 0xc0, 0x40, 0x00, 0x40, 0xce,
            ][..],
        ),
        (
            0xf9,
            &[
                0x65, 0x88, 0x82, 0x08, 0x2f, 0xfb, 0x58, 0xac, 0x82, 0xe8, 0x8b, 0x9f,
            ][..],
        ),
    ] {
        let mut params = AvcParameterSets::default();
        assert!(params.observe_bytes(Bytes::from_static(&[
            0x67, 0xf4, 0x00, 0x28, 0xac, 0xec, 0x44, 0xc8
        ])));
        assert!(params.observe_bytes(Bytes::from(vec![0x68, pps, 0x08, 0x32, 0x08, 0xb0])));
        let slices = [Slice {
            nal,
            parameters: &params,
        }];
        let mut decoder = Decoder::default();
        decoder
            .decode(0, &key[0].slices(), Capture::default(), || false)
            .unwrap();
        let report = decoder.inspect(1, &slices, 0, Capture::default(), || false);
        assert!(
            matches!(
                report.parsed,
                Err(DecodeError::Macroblock {
                    slice: 0,
                    address: 0,
                    ..
                })
            ),
            "{:?}",
            report.parsed.err()
        );
        assert!(
            report
                .tree
                .find_by_path("body.symbols.macroblock[0].mb_field_decoding_flag")
                .is_some()
        );
        assert!(
            report
                .tree
                .find_by_path("body.symbols.macroblock[0].mb_type")
                .is_some()
        );
        assert!(
            decoder
                .decode(2, &key[1].slices(), Capture::default(), || false)
                .is_err()
        );
        decoder
            .decode(3, &key[0].slices(), Capture::default(), || false)
            .unwrap();
    }
}

// A five-macroblock CAVLC skip_run cannot end an MBAFF slice.
// The original second slice skips all six macroblocks (ue(6) + stop).
#[test]
fn half_a_pair_or_an_out_of_bounds_first_map_unit_cannot_commit() {
    let data = include_bytes!("../../../tests/fixtures/mbaff-skip-cavlc.264");
    let units = stream(Bytes::from_static(data));
    let mut decoder = Decoder::default();
    let mut slices = units[1].slices();
    assert_eq!(slices[1].nal, [0x41, 0x21, 0xa2, 0x37, 0x9e, 0x78]);
    for (nal, reason) in [
        (
            &[0x41, 0x21, 0xa2, 0x37, 0x9e, 0x68][..],
            "incomplete macroblock pair",
        ),
        (
            &[0x41, 0x39, 0xa2, 0x37, 0x9e, 0x78][..],
            "first_mb_in_slice",
        ),
    ] {
        decoder
            .decode(0, &units[0].slices(), Capture::default(), || false)
            .unwrap();
        slices[1].nal = nal;
        let mut traced = decoder.clone();
        let report = traced.inspect(1, &slices, 1, Capture::default(), || false);
        let plain = decoder.decode(1, &slices, Capture::default(), || false);
        for result in [plain, report.parsed] {
            assert!(
                matches!(result,Err(DecodeError::Invalid(why)) if why==reason),
                "{:?}",
                result.err()
            );
        }
        assert_eq!(decoder.tracker.reference_count(), 0);
        assert!(decoder.drain().is_empty());
    }
}

// JM 19.0, I picture, 64×64, QP 26. Disabled deblocking isolates the
// field scan, spatial prediction and entropy contexts from the filter.
// JM reconstruction and independent FFmpeg output agree byte for byte.
#[test]
fn field_pairs_reconstruct_in_their_own_sample_grid() {
    for (data, hashes) in [
        (
            include_bytes!("../../../tests/fixtures/mbaff-field-cavlc.264").as_slice(),
            [0x39f3dbbe1831b613, 0x5325adb304925c2b, 0x8e1e62937607f75b],
        ),
        (
            include_bytes!("../../../tests/fixtures/mbaff-field-cabac.264").as_slice(),
            [0x468504f52934f42d, 0x0e5cbf46f89cdbdc, 0x44ee6b19d787268c],
        ),
        (
            include_bytes!("../../../tests/fixtures/mbaff-mixed-cabac.264").as_slice(),
            [0x676ca2d4349ea834, 0x141f9da7340d1f47, 0x9369f4f0bcdf3ebb],
        ),
        (
            include_bytes!("../../../tests/fixtures/mbaff-mixed-cavlc.264").as_slice(),
            [0xc0c1606583b547ff, 0x955642010c818f75, 0x85d8f159daecf2d0],
        ),
    ] {
        let units = stream(Bytes::from_static(data));
        let slices = units[0].slices();
        let capture = Capture {
            blocks: true,
            point: None,
        };
        let plain = Decoder::default()
            .decode(0, &slices, capture, || false)
            .unwrap();
        let report = Decoder::default().inspect(0, &slices, 0, capture, || false);
        let frame = report.parsed.unwrap();
        assert_eq!(frame.pixels, plain.pixels);
        assert_eq!(frame.observations[0].blocks, plain.observations[0].blocks);
        assert_eq!(frame.slices[0].filter.disable_idc, 1);
        let tree = &report.tree;
        assert!(tree.diagnostics.is_empty());
        assert!(tree.omitted_ranges().is_empty());
        let nal = slices[0].nal;
        assert_eq!(tree.root().unwrap().span.byte_range(), 0..nal.len());
        let blocks = frame.observations[0].blocks.as_ref().unwrap();
        assert!(blocks.iter().any(|m| m.field_coded));
        for pair in 0..8 {
            let top = frame.pixels.geometry.raster_index(pair * 2);
            let bot = frame.pixels.geometry.raster_index(pair * 2 + 1);
            assert_eq!(blocks[top].field_coded, blocks[bot].field_coded);
            let path = format!(
                "body.symbols.macroblock[{}].mb_field_decoding_flag",
                pair * 2
            );
            let field = blocks[top].field_coded;
            if field {
                for n in 0..2 {
                    let mb = pair * 2 + n;
                    let path = format!("body.symbols.macroblock[{mb}].mb_origin_y");
                    let line = 32 * (pair / 4) + n;
                    assert_eq!(
                        tree.find_by_path(&path).unwrap().value,
                        wire_codec::SyntaxValue::UInt(line as u64)
                    );
                }
            }
            if frame.slices[0].cabac {
                let value = tree.find_by_path(&format!("{path}.value")).unwrap();
                assert_eq!(value.value, wire_codec::SyntaxValue::Int(i64::from(field)));
                let inc = u64::from(top % 4 != 0 && blocks[top - 1].field_coded)
                    + u64::from(top >= 8 && blocks[top - 8].field_coded);
                let ctx = tree.find_by_path(&format!("{path}.ctx_idx")).unwrap();
                assert_eq!(ctx.value, wire_codec::SyntaxValue::UInt(70 + inc));
            } else {
                let node = tree.find_by_path(&format!("{path}.code_bit")).unwrap();
                assert_eq!(node.value, wire_codec::SyntaxValue::Bool(field));
                assert_eq!(node.span.effective_bits, 1);
                assert_eq!(
                    tree.node_at_bit(node.span.start),
                    wire_codec::BitHit::Node(node.id)
                );
            }
        }
        if nal.ends_with(&[0, 0, 3]) {
            let pos = wire_codec::BitPos::new(nal.len() as u32 - 1, 7);
            assert!(matches!(
                tree.node_at_bit(pos),
                wire_codec::BitHit::EmulationPreventionByte { .. }
            ));
        }
        assert_eq!(
            visible_hashes(vec![0], BTreeMap::from([(0, frame.pixels)])),
            hashes
        );
    }
}

// Mixed pairs, 12-bit 4:2:0 and 4:2:2 with temporal and spatial direct
// prediction (JM 19.0). The last stream is 10-bit monochrome x264, BFF,
// implicit weighting and two slices. Hashes are over displayed planes.
#[test]
fn field_motion_and_filter_probes_read_the_selected_parity() {
    let mut methods = [false; 3];
    let mut opposite = false;
    for (data, count, hashes) in [
        (
            include_bytes!("../../../tests/fixtures/mbaff-direct-temporal.264").as_slice(),
            7,
            [0xcbf4082756d8d061, 0xdf4fc8019882459f, 0x32894478493504a8],
        ),
        (
            include_bytes!("../../../tests/fixtures/mbaff-direct-spatial.264").as_slice(),
            7,
            [0xd7bffcea9f7db89f, 0x937e843e3900a1cf, 0xa12507a6aadb8058],
        ),
        (
            include_bytes!("../../../tests/fixtures/mbaff-weighted.264").as_slice(),
            13,
            [0x1c7039609f428dc5, 0xcbf29ce484222325, 0xcbf29ce484222325],
        ),
    ] {
        let units = stream(Bytes::from_static(data));
        assert_eq!(units.len(), count);
        let mut decoder = Decoder::default();
        let mut pictures = BTreeMap::new();
        let mut order = Vec::new();
        let mut parities = [false; 2];
        for (i, unit) in units.iter().enumerate() {
            let before = decoder.clone();
            let slices = unit.slices();
            let capture = Capture {
                blocks: true,
                point: None,
            };
            let frame = decoder
                .decode(i as u32, &slices, capture, || false)
                .unwrap();
            let g = frame.pixels.geometry;
            // Probe one pair per picture. Exercise alternate fields and direct modes.
            let blocks = frame.observations[0].blocks.as_ref().unwrap();
            let site = blocks
                .iter()
                .filter(|b| b.field_coded)
                .flat_map(|b| b.cells.iter().enumerate().map(move |(i, c)| (b, i, c)))
                .max_by_key(|(b, _, cell)| {
                    let odd = cell.motion.iter().flatten().any(|m| m.index % 2 == 1);
                    (!opposite && odd, cell.direct || b.mode == Mode::Direct, odd)
                });
            if let Some((pair, cell, _)) = site {
                let first = pair.address & !1;
                let [x, y] = g.origin(g.raster_index(first as usize), false);
                for (n, rows) in [Rows::Top, Rows::Bottom].into_iter().enumerate() {
                    let point = (
                        (x + cell % 4 * 4 + 2) as u32,
                        (y + cell / 4 * 8 + 6 + n) as u32,
                    );
                    let captured = before
                        .clone()
                        .decode(
                            i as u32,
                            &slices,
                            Capture {
                                point: Some(point),
                                ..capture
                            },
                            || false,
                        )
                        .unwrap();
                    assert_eq!(captured.pixels, frame.pixels);
                    let probe = captured.observations[0].sample.as_ref().unwrap();
                    assert_eq!(probe.point, point);
                    assert_eq!(probe.address, first + n as u32);
                    assert_eq!(probe.rows, rows);
                    assert_eq!(
                        g.macroblock_at(blocks, point).unwrap().address,
                        probe.address
                    );
                    if g.chroma.subsampling() == Some((1, 1)) {
                        assert!(frame.field_chroma.as_ref().unwrap()[first as usize / 2]);
                    } else {
                        assert!(frame.field_chroma.is_none());
                    }
                    let local = (point.0, point.1 / 2);
                    assert!(probe.unit.rect.contains(local));
                    methods[0] |= matches!(probe.unit.method, Method::SpatialDirect { .. });
                    methods[1] |= probe.unit.method == Method::TemporalDirect;
                    methods[2] |= matches!(probe.unit.weighting, Weighting::Implicit(_));
                    let slice = blocks[g.raster_index(probe.address as usize)].slice_index;
                    for (c, plane) in probe.planes.iter().enumerate() {
                        let grid = g.grid(c);
                        assert_eq!(plane.point, (local.0 >> grid.x, local.1 >> grid.y));
                        assert!(plane.rect.contains(plane.point));
                        let r = plane.filter.rect;
                        assert!(r.contains(plane.point));
                        for (k, &value) in plane.filter.after.iter().enumerate() {
                            let x = r.x as usize + k % r.width as usize;
                            let y = r.y as usize + k / r.width as usize;
                            assert_eq!(value, frame.pixels.planes[c].at(x, 2 * y + n));
                        }
                        for input in &plane.inputs {
                            if let Source::Inter {
                                motion,
                                picture,
                                list,
                                ..
                            } = input.source
                            {
                                let refs = &frame.picture.slices[slice as usize].lists[list];
                                assert_eq!(
                                    refs[usize::from(motion.index / 2)].map(|r| r.id),
                                    Some(picture)
                                );
                                let other = usize::from(motion.index % 2);
                                assert!(!input.reads.is_empty());
                                assert!(
                                    input.reads.iter().all(|r| r.at.1 as usize % 2 == n ^ other)
                                );
                                opposite |= other == 1;
                                parities[n] = true;
                            }
                        }
                    }
                }
            }
            order.extend(frame.ready);
            pictures.insert(frame.id, frame.pixels);
        }
        assert_eq!(parities, [true; 2]);
        order.extend(decoder.drain());
        assert_eq!(order.len(), count);
        assert_eq!(visible_hashes(order, pictures), hashes);
    }
    assert_eq!(methods, [true; 3]);
    assert!(opposite);
}
