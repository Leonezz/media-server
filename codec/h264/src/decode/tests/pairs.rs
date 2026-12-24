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
            assert_eq!(frame.blocks, plain.blocks);
            assert_eq!(frame.sample, plain.sample);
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
                let origin = frame.sample.unwrap().origin.unwrap();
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
            let blocks = frame.blocks.unwrap();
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
fn field_pair_is_detected_before_prediction_and_does_not_publish_a_picture() {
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
            matches!(report.parsed,Err(DecodeError::Macroblock{slice:0,address:0,ref source})
            if matches!(source.as_ref(),DecodeError::Unsupported("field-coded macroblock pair"))),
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
                .is_none()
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
