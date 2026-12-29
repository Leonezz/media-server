//! Frame pictures and complementary field pictures in interlaced sequences.
use super::*;

const CABAC: &[u8] = include_bytes!("../../../tests/fixtures/paff-frame-cabac.264");
const CAVLC: &[u8] = include_bytes!("../../../tests/fixtures/paff-frame-cavlc.264");

// libx264 fake-interlaced=1, two slices per picture, testsrc2 at 50×36.
// Six pictures with B reordering. FFmpeg visible plane hashes include
// the bottom four lines in the second map unit row.
#[test]
fn frame_slices_keep_full_height_crop_and_reordering_in_both_entropy_modes() {
    for (bytes, cabac, expected) in [
        (
            CABAC,
            true,
            [0xea2dd4c6571b8851, 0xbdf3e4e0aae3bc89, 0xb8305dc5738bfde1],
        ),
        (
            CAVLC,
            false,
            [0xa0de4deb16c4591c, 0xa0729401b5522095, 0x11c6792605117b73],
        ),
    ] {
        let mut decoder = Decoder::default();
        let mut traced = Decoder::default();
        let mut order = Vec::new();
        let mut pictures = BTreeMap::new();
        for (i, unit) in stream(Bytes::from_static(bytes)).iter().enumerate() {
            let slices = unit.slices();
            assert_eq!(slices.len(), 2);
            for &slice in &slices {
                let (h, s) = slice.parameters.parse_slice(slice.nal).unwrap();
                assert!(!s.frame_mbs_only());
                assert_eq!(s.mb_adaptive_frame_field_flag, Some(false));
                assert_eq!(h.field_pic_flag, Some(false));
                assert!(s.supports_reconstruction());
                slice.check_configuration().unwrap();
            }
            let capture = Capture {
                blocks: true,
                point: Some((49, 35)),
            };
            let frame = decoder
                .decode(i as u32, &slices, capture, || false)
                .unwrap();
            let report = traced.inspect(i as u32, &slices, 1, capture, || false);
            let other = report.parsed.unwrap();
            assert_eq!(other.pixels, frame.pixels);
            assert_eq!(other.observations[0].sample, frame.observations[0].sample);
            assert_eq!(other.ready, frame.ready);
            let bit = report
                .tree
                .find_by_path("slice_header.field_pic_flag")
                .unwrap();
            assert_eq!(bit.value, wire_codec::SyntaxValue::Bool(false));
            assert_eq!(bit.span.effective_bits, 1);
            let g = frame.pixels.geometry;
            assert_eq!(
                (g.width, g.height, g.crop.width, g.crop.height),
                (64, 64, 50, 36)
            );
            assert_eq!(frame.slices[1].first_mb, 8);
            assert_eq!(frame.slices[1].cabac, cabac);
            let blocks = frame.observations[0].blocks.as_ref().unwrap();
            assert_eq!(blocks.len(), 16);
            assert!(
                blocks
                    .iter()
                    .enumerate()
                    .all(|(j, m)| m.slice_index == (j / 8) as u32)
            );
            order.extend(frame.ready);
            pictures.insert(frame.id, frame.pixels);
        }
        order.extend(decoder.drain());
        assert_eq!(order.len(), 6);
        assert_eq!(visible_hashes(order, pictures), expected);
    }
}

#[test]
fn individual_field_headers_are_valid_but_incomplete_for_display() {
    // JM 19.0, PicInterlace=1. Prefixes extend through the full slice
    // headers of the leading top IDR and its complementary bottom field.
    let mut params = AvcParameterSets::default();
    for nal in [
        &[0x67, 0xf4, 0x00, 0x28, 0xac, 0xec, 0x44, 0x48][..],
        &[0x68, 0xd9, 0x08, 0x32, 0x08, 0xb0],
    ] {
        assert!(params.observe_bytes(Bytes::copy_from_slice(nal)));
    }
    let units = stream(Bytes::from_static(CABAC));
    let mut decoder = Decoder::default();
    for (bottom, nal) in [
        (false, &[0x65, 0x88, 0x85, 0x00, 0xbf, 0x6e, 0x0e, 0x02][..]),
        (true, &[0x41, 0x9a, 0x18, 0xec, 0xb2, 0xe9, 0x44, 0x71][..]),
    ] {
        let slice = Slice {
            nal,
            parameters: &params,
        };
        let (header, sps) = params.parse_slice(nal).unwrap();
        assert!(sps.supports_reconstruction());
        assert_eq!(header.field_pic_flag, Some(true));
        assert_eq!(header.bottom_field_flag, Some(bottom));
        slice.check_configuration().unwrap();
        let report = decoder.inspect(1, &[slice], 0, Capture::default(), || false);
        assert!(matches!(
            report.parsed,
            Err(DecodeError::Invalid("missing complementary field"))
        ));
        assert_eq!(
            report
                .tree
                .find_by_path("slice_header.bottom_field_flag")
                .unwrap()
                .value,
            wire_codec::SyntaxValue::Bool(bottom)
        );
        let key = units[0].slices();
        decoder
            .decode(0, &key, Capture::default(), || false)
            .unwrap();
        assert!(matches!(
            decoder.decode(1, &[key[0], slice], Capture::default(), || false),
            Err(DecodeError::MultiplePictures)
        ));
        assert!(
            decoder
                .decode(2, &units[1].slices(), Capture::default(), || false)
                .is_err()
        );
        decoder
            .decode(3, &key, Capture::default(), || false)
            .unwrap();
    }
}

#[test]
fn full_frame_height_counts_towards_picture_and_reference_budgets() {
    let units = stream(Bytes::from_static(CABAC));
    let slice = units[0].slices()[0];
    let (_, sps) = slice.parameters.parse_slice(slice.nal).unwrap();
    let mut sps = sps.clone();
    sps.frame_cropping = None;
    sps.pic_width_in_mbs_minus1 = 511;
    sps.pic_height_in_map_units_minus1 = 135;
    sps.max_num_ref_frames = 5;
    assert_eq!(Geometry::from_sps(&sps).unwrap().count(), 139264);
    sps.max_num_ref_frames = 6;
    assert!(matches!(
        Geometry::from_sps(&sps),
        Err(DecodeError::Limit("reference sample storage"))
    ));
    sps.pic_height_in_map_units_minus1 += 1;
    assert!(matches!(
        Geometry::from_sps(&sps),
        Err(DecodeError::Limit("picture dimensions"))
    ));
    sps.pic_height_in_map_units_minus1 = u64::MAX;
    assert!(matches!(
        Geometry::from_sps(&sps),
        Err(DecodeError::Limit("picture dimensions"))
    ));
}

#[test]
fn changing_pair_mode_invalidates_references_until_an_idr() {
    let units = stream(Bytes::from_static(CABAC));
    let mut tracker = crate::picture::PictureTracker::default();
    let key = units[0].slices()[0];
    let delta = units[1].slices()[0];
    let (idr, sps) = key.parameters.parse_slice(key.nal).unwrap();
    tracker.push(1, [Ok((idr.clone(), sps))]).unwrap();
    let mut changed = sps.clone();
    changed.mb_adaptive_frame_field_flag = Some(true);
    let (p, _) = delta.parameters.parse_slice(delta.nal).unwrap();
    assert!(tracker.push(2, [Ok((p, &changed))]).is_err());
    assert_eq!(tracker.retained_references().count(), 0);
    tracker.push(3, [Ok((idr, &changed))]).unwrap();
}

// JM 19.0 PicInterlace=1 and 2. Reference luma/chroma hashes from the
// decoded, interleaved 64×64 frames, including both fields of B pictures.
#[test]
fn complementary_fields_are_a_single_atomic_display_output() {
    for (data, counts, expected) in [
        (
            include_bytes!("../../../tests/fixtures/paff-fields-cabac.264").as_slice(),
            &[2; 7][..],
            [0x1977ee819495fc7e, 0x0c4e6501cc6edcf3, 0x44b148cd12a84280],
        ),
        (
            include_bytes!("../../../tests/fixtures/paff-mixed-cavlc.264").as_slice(),
            &[1, 1, 1, 2][..],
            [0x723311de2788b665, 0xb27166b0298e9b5a, 0xa90a7345e032b0f9],
        ),
    ] {
        let units = stream(Bytes::from_static(data));
        let mut decoder = Decoder::default();
        let mut traced = Decoder::default();
        let mut order = Vec::new();
        let mut pictures = BTreeMap::new();
        let mut frames = display_slices(&units);
        for (id, &count) in counts.iter().enumerate() {
            let id = id as u32;
            let slices = frames.next().unwrap();
            assert_eq!(slices.len(), count);
            let capture = Capture {
                blocks: true,
                point: Some((5, 63)),
            };
            let image = decoder.decode(id, &slices, capture, || false).unwrap();
            let report = traced.inspect(id, &slices, count - 1, capture, || false);
            let other = report.parsed.unwrap();
            assert_eq!(image.pixels, other.pixels);
            assert_eq!(image.observations[0].sample, other.observations[0].sample);
            let blocks = image.observations[0].blocks.as_ref().unwrap();
            assert_eq!(blocks.len(), 16);
            if count == 2 {
                let flag = report
                    .tree
                    .find_by_path("slice_header.bottom_field_flag")
                    .unwrap();
                assert_eq!(flag.value, wire_codec::SyntaxValue::Bool(true));
                assert_eq!(image.slices[0].macroblocks, 8);
                assert_eq!(image.slices[1].macroblocks, 8);
                for (position, mb) in blocks.iter().enumerate() {
                    assert!(mb.field_coded);
                    assert_eq!(mb.slice_index as usize, position / 4 % 2);
                }
            }
            order.extend(image.ready);
            pictures.insert(id, image.pixels);
        }
        assert!(frames.next().is_none());
        order.extend(decoder.drain());
        assert_eq!(order.len(), counts.len());
        assert_eq!(visible_hashes(order, pictures), expected);
    }
}

#[test]
fn a_failed_second_field_discards_the_first_and_cancellation_is_retryable() {
    for data in [
        include_bytes!("../../../tests/fixtures/paff-fields-cabac.264").as_slice(),
        include_bytes!("../../../tests/fixtures/paff-mix-weight-tff.264").as_slice(),
        include_bytes!("../../../tests/fixtures/paff-staged-bff.264").as_slice(),
    ] {
        check_field_retry(data);
    }
}

fn check_field_retry(data: &'static [u8]) {
    let units = stream(Bytes::from_static(data));
    let mut frames = display_slices(&units);
    let key = frames.next().unwrap();
    let next = frames.next().unwrap();
    let mut decoder = Decoder::default();
    let decode = |decoder: &mut Decoder, id, slices: &[Slice<'_>]| {
        decoder.decode(id, slices, Capture::default(), || false)
    };
    let original = decode(&mut decoder, 0, &key).unwrap();
    let mut steps = 0;
    let target = decoder
        .clone()
        .decode(1, &next, Capture::default(), || {
            steps += 1;
            false
        })
        .unwrap();
    let mut count = 0;
    let cancelled = decoder.decode(1, &next, Capture::default(), || {
        count += 1;
        count == steps
    });
    assert!(matches!(cancelled, Err(DecodeError::Cancelled)));
    let retry = decode(&mut decoder, 1, &next).unwrap();
    assert_eq!(retry.pixels, target.pixels);
    assert_eq!(retry.ready, target.ready);
    for malformed in [
        vec![key[0]],
        vec![key[0], key[0]],
        vec![key[0], key[1], key[0]],
        vec![
            key[0],
            Slice {
                nal: &key[1].nal[..key[1].nal.len() / 2],
                ..key[1]
            },
        ],
    ] {
        assert!(decode(&mut decoder, 0, &malformed).is_err());
        assert!(decoder.drain().is_empty());
        assert!(decode(&mut decoder, 1, &next).is_err());
        assert_eq!(
            decode(&mut decoder, 0, &key).unwrap().pixels,
            original.pixels
        );
    }
}

// Main profile, 16x32 CAVLC. The first pair carries two distinct
// I_PCM fields. The first field of pair 1 drops only the old top field.
// Both P-skip fields in pair 2 explicitly select the surviving bottom
// field. These are the native plane values from FFmpeg's H.264 decoder.
#[test]
fn single_field_eviction_preserves_the_other_field_and_its_samples() {
    for (data, expected) in [
        (
            include_bytes!("../../../tests/fixtures/paff-forget-top-tff.264"),
            [[40, 180], [40, 180], [180, 180]],
        ),
        (
            include_bytes!("../../../tests/fixtures/paff-forget-top-bff.264"),
            [[180, 40], [40, 40], [40, 40]],
        ),
    ] {
        check_field_planes(data, expected);
    }
}

// The first field of pair 1 predicts from pair 0 before resetting the DPB.
// Its sibling predicts from the new field 0. JM 19.0 and FFmpeg agree on
// all Y, Cb, Cr samples for both decoding orders.
#[test]
fn first_field_reset_preserves_prediction_and_restarts_reference_numbering() {
    check_field_planes(
        include_bytes!("../../../tests/fixtures/paff-reset-tff.264"),
        [[40, 180], [40, 40], [40, 40]],
    );
    check_field_planes(
        include_bytes!("../../../tests/fixtures/paff-reset-bff.264"),
        [[180, 40], [40, 40], [40, 40]],
    );
}

#[test]
fn second_field_reset_starts_a_different_picture_and_invalidates_the_chain() {
    let units = stream(Bytes::from_static(include_bytes!(
        "../../../tests/fixtures/paff-reset-tff.264"
    )));
    let mut pairs = display_slices(&units);
    let key = pairs.next().unwrap();
    let valid = pairs.next().unwrap();
    let mut other = pairs.next().unwrap();
    // Bottom P-skip, frame_num 1, POC 3, MMCO 5. Despite consecutive
    // frame_num values being equal this is not a pair (§3.37).
    other[1].nal = &[0x41, 0xe3, 0x86, 0x4d, 0xa5];
    let h = other[1].parameters.parse_slice(other[1].nal).unwrap().0;
    assert!(h.marking.has_mmco5());
    assert_eq!(h.frame_num, 1);
    assert_eq!(h.bottom_field_flag, Some(true));
    let mut decoder = Decoder::default();
    let decode = |decoder: &mut Decoder, id, slices: &[Slice<'_>]| {
        decoder.decode(id, slices, Capture::default(), || false)
    };
    assert!(decode(&mut decoder, 0, &key).unwrap().ready.is_empty());
    let mut traced = decoder.clone();
    let report = traced.inspect(1, &other, 1, Capture::default(), || false);
    assert!(matches!(report.parsed, Err(DecodeError::MultiplePictures)));
    assert!(matches!(
        decode(&mut decoder, 1, &other),
        Err(DecodeError::MultiplePictures)
    ));
    for d in [&mut decoder, &mut traced] {
        assert!(d.tracker.retained_references().next().is_none());
        assert!(d.output.drain().is_empty());
        assert!(decode(d, 1, &valid).is_err());
        decode(d, 0, &key).unwrap();
        let reset = decode(d, 1, &valid).unwrap();
        assert_eq!(reset.ready, [0]);
        assert_eq!(reset.picture.prediction_fields, [2, 1]);
        assert_eq!(d.stores[0].by_id(1).unwrap().fields, [0, 1]);
        // Exercise the temporary surface used between fields, too.
        let mut partial = Store::default();
        partial.stage_field(
            1,
            &reset.picture,
            crate::picture::Parity::Top,
            reset.pixels.geometry,
            &[],
            None,
        );
        assert_eq!(partial.by_id(1).unwrap().fields, [0, 1]);
        assert_eq!(d.drain(), [1]);
    }
}

fn check_field_planes(data: &'static [u8], expected: [[u16; 2]; 3]) {
    let units = stream(Bytes::from_static(data));
    let mut decoder = Decoder::default();
    let mut ready = Vec::new();
    for (id, slices) in display_slices(&units).enumerate() {
        let picture = decoder
            .decode(id as u32, &slices, Capture::default(), || false)
            .unwrap();
        ready.extend(picture.ready);
        assert_eq!(picture.pixels.planes.len(), 3);
        for (c, plane) in picture.pixels.planes.iter().enumerate() {
            let edge = if c == 0 { 16 } else { 8 };
            assert_eq!(plane.visible_rows().len(), 2 * edge);
            for (y, row) in plane.visible_rows().enumerate() {
                assert_eq!(row.len(), edge);
                let value = expected[id][y % 2] + 10 * c as u16;
                assert!(
                    row.iter().all(|&x| x == value),
                    "pair {id} plane {c} row {y}, expected {value}, got {row:?}"
                );
            }
        }
    }
    ready.extend(decoder.drain());
    assert_eq!(ready, [0, 1, 2]);
}

// Three independently generated Main 16x32 PAFF streams. The B-skip
// field must use implicit [32,32] weights when either reference is long
// term. Both references carry different luma and chroma values.
#[test]
fn long_term_field_samples_follow_the_class_at_the_start_of_the_slice() {
    // MMCO 3 promotes both old fields, then MMCO 2 discards the top
    // one. The current bottom field averages the surviving old bottom
    // and the newly decoded top. JM 19.0 and FFmpeg agree byte for byte.
    check_field_planes(
        include_bytes!("../../../tests/fixtures/paff-mix-weight-tff.264"),
        [[40, 180], [40, 110], [180, 180]],
    );
    // The first field itself takes LT index 1 with MMCO 6. Its new
    // sibling uses it immediately, before either surface is committed.
    check_field_planes(
        include_bytes!("../../../tests/fixtures/paff-staged-bff.264"),
        [[180, 40], [110, 40], [110, 110]],
    );
    // Long-term IDR, followed by MMCO 2 on only its top field.
    // Reference samples from the JM 19.0 decoder.
    check_field_planes(
        include_bytes!("../../../tests/fixtures/paff-long-idr.264"),
        [[40, 180], [40, 180], [180, 180]],
    );
}

#[test]
fn promotion_depends_on_which_fields_are_short_term_when_mmco_three_runs() {
    use crate::slice::{Mmco::*, RefMarking::Adaptive};
    // §7.4.3.3, notes 3–4. Release the old bottom field before promoting
    // its sibling. The B field and both subsequent P fields use the top.
    let data = include_bytes!("../../../tests/fixtures/paff-order-release-bff.264");
    check_field_planes(data, [[180, 40], [110, 40], [180, 180]]);
    let units = stream(Bytes::from_static(data));
    let mut pairs = display_slices(&units);
    let key = pairs.next().unwrap();
    let mut pair = pairs.next().unwrap();
    let marking = |slice: Slice<'_>| slice.parameters.parse_slice(slice.nal).unwrap().0.marking;
    let promote = AssignLong {
        difference: 3,
        index: 1,
    };
    assert_eq!(
        marking(pair[0]),
        Adaptive(vec![SetMaxLongPlusOne(3), ForgetShort(2), promote])
    );
    // Only reverse the last two commands. A later MMCO 1 cannot replace
    // the other MMCO 3 required for a complete short-term pair.
    pair[0].nal = &[0x41, 0xe3, 0x85, 0x49, 0x48, 0x46, 0x92, 0xd2, 0x80];
    assert_eq!(
        marking(pair[0]),
        Adaptive(vec![SetMaxLongPlusOne(3), promote, ForgetShort(2)])
    );
    let mut decoder = Decoder::default();
    decoder
        .decode(0, &key, Capture::default(), || false)
        .unwrap();
    let mut trace = decoder.clone();
    for result in [
        decoder.decode(1, &pair, Capture::default(), || false),
        trace
            .inspect(1, &pair, 0, Capture::default(), || false)
            .parsed,
    ] {
        assert!(matches!(
            result,
            Err(DecodeError::Header(H264CodecError::SyntaxError(_)))
        ));
    }
    for d in [&mut decoder, &mut trace] {
        assert!(d.tracker.retained_references().next().is_none());
        assert!(d.drain().is_empty());
    }
}
