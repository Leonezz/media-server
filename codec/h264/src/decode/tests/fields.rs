//! Frame-coded pictures in sequences that also permit field pictures.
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
            assert_eq!(other.sample, frame.sample);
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
            let blocks = frame.blocks.unwrap();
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
fn field_headers_are_inspectable_but_cannot_enter_a_frame_transaction() {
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
        assert!(matches!(
            slice.check_configuration(),
            Err(DecodeError::Unsupported("field picture"))
        ));
        let report = decoder.inspect(1, &[slice], 0, Capture::default(), || false);
        assert!(matches!(
            report.parsed,
            Err(DecodeError::Unsupported("field picture"))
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
            Err(DecodeError::Unsupported("field picture"))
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
