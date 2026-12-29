use super::{
    pictures::{failure, layout, picture},
    predictive, split_at,
    support::field,
    syntax,
};
use codec_mpeg_video::{
    VideoError,
    visual::picture::{
        BMotion, Combined, Dbquant, Directions, FutureReference, MacroblockType, Picture,
    },
};
use wire_codec::{BitPos, NodeStatus, SyntaxValue, WireDecodeWith, WireInspectWith};

const FIRST: &str = "video_object_plane.coded.video_packet[0].macroblock[0]";
const HEADER: &str = "video_object_plane.coded.video_packet[1].header";

// B-VOP at 1/8 s, optional top-field-first, no alternate scan.
pub(super) fn prefix(forward: u64, backward: u64, field: bool, quant: u64) -> Vec<(u32, u64)> {
    let mut bits = vec![(2, 2), (1, 0), (1, 1), (3, 1), (1, 1), (1, 1), (3, 0)];
    if field {
        bits.push((2, 2));
    }
    bits.extend([(5, quant), (3, forward), (3, backward)]);
    bits
}

#[test]
fn a_coded_intra_reference_implies_no_skips_and_an_uncoded_reference_is_rejected() {
    let ctx = layout(8, 16, false, false);
    let mut i = super::pictures::prefix(0, 3);
    i.extend([super::pictures::INTRA, super::pictures::DC]);
    let r = FutureReference::try_from(&picture(&syntax(0xb6, &i), ctx).0).unwrap();
    let mut b = prefix(1, 1, false, 5);
    b.push((1, 1));
    let (p, t) = picture(&syntax(0xb6, &b), &r);
    field(&t, &format!("{FIRST}.modb"), 55, 1, 1);
    assert_eq!(
        p.packets()[0].macroblocks()[0].kind(),
        MacroblockType::Bidirectional
    );

    b.pop();
    b.extend([(2, 1), (4, 0)]);
    let t = failure(&syntax(0xb6, &b), &r);
    let bad = t.find_by_path(&format!("{FIRST}.mb_type")).unwrap();
    assert_eq!(bad.status, NodeStatus::Invalid);
    assert_eq!(bad.span, t.diagnostics[0].span);

    let uncoded = syntax(0xb6, &[(2, 1), (1, 0), (1, 1), (3, 1), (1, 1), (1, 0)]);
    assert!(FutureReference::try_from(&picture(&uncoded, ctx).0).is_err());
}

pub(super) fn reference(ctx: Combined, interlaced: bool, skips: &[bool]) -> FutureReference {
    let mut bits = predictive::prefix(1, interlaced);
    for &skip in skips {
        if skip {
            bits.push((1, 1));
        } else {
            bits.push((4, 7)); // Inter, CBP 0
            if interlaced {
                bits.push((1, 0));
            }
            bits.push((2, 3));
        }
    }
    let p = picture(&syntax(0xb6, &bits), ctx).0;
    FutureReference::try_from(&p).unwrap()
}

#[test]
fn a_future_p_skip_consumes_no_bits_and_is_distinct_from_direct() {
    // FFmpeg at 8 Hz, -bf 2 -q:v 3. Stationary and moving bars.
    let ctx = layout(8, 32, false, false);
    for (p, b, first) in [
        (
            &b"\0\0\x01\xb6\x57\xc0\xce"[..],
            &b"\0\0\x01\xb6\x93\x81\x92"[..],
            MacroblockType::CoLocatedSkip,
        ),
        (
            &b"\0\0\x01\xb6\x57\xc0\xcb\x82\x0d"[..],
            &b"\0\0\x01\xb6\x93\x81\x93\x7f"[..],
            MacroblockType::Bidirectional,
        ),
    ] {
        let future = FutureReference::try_from(&picture(p, ctx).0).unwrap();
        let (pic, t) = picture(b, &future);
        let [left, right] = pic.packets()[0].macroblocks() else {
            panic!()
        };
        assert_eq!(left.kind(), first);
        assert_eq!(right.kind(), MacroblockType::CoLocatedSkip);
        assert!(right.bidirectional().is_none());
        assert!(right.blocks().iter().all(Option::is_none));
        let node = t
            .find_by_path(&format!("{FIRST}.co_located_not_coded"))
            .unwrap();
        assert_eq!(node.span.start, BitPos::from_total_bits(0, 55));
        assert_eq!(node.span.wire_bits(), 0);
        if first == MacroblockType::CoLocatedSkip {
            assert_eq!(node.value, SyntaxValue::Bool(true));
            assert_eq!(t.find_by_path(FIRST).unwrap().span.wire_bits(), 0);
        } else {
            assert_eq!(node.value, SyntaxValue::Bool(false));
            assert_eq!(left.bidirectional().unwrap().motion, BMotion::Direct(None));
            field(&t, &format!("{FIRST}.modb"), 55, 1, 1);
        }
        for split in 1..b.len() {
            assert_eq!(
                Picture::decode_with_exact(split_at(b, split), &future).unwrap(),
                pic
            );
        }
        assert!(FutureReference::try_from(&pic).is_err());
        assert!(matches!(
            Picture::decode_with_exact(b, ctx),
            Err(VideoError::Macroblock(_))
        ));
        failure(b, ctx);
        for end in 0..b.len() {
            failure(&b[..end], &future);
        }
    }
}

#[test]
fn selectors_precede_all_four_field_vectors_and_each_direction_has_its_own_range() {
    let ctx = layout(8, 16, true, false);
    let r = reference(ctx, true, &[false]);
    let mut bits = prefix(2, 3, true, 5);
    bits.extend([
        (2, 1),
        (2, 1),
        (1, 1),
        (4, 0b1001), // interpolated fields
        (3, 2),
        (1, 1),
        (1, 1),
        (1, 1),
        (3, 3),
        (1, 0), // (+1,0), (0,-1)
        (1, 1),
        (3, 2),
        (2, 2),
        (3, 2),
        (2, 3),
        (1, 1), // (0,+1), (+1,0)
    ]);
    let raw = syntax(0xb6, &bits);
    let (pic, t) = picture(&raw, &r);
    let mb = pic.packets()[0].macroblocks()[0].bidirectional().unwrap();
    assert_eq!((mb.dbquant, mb.cbpb, mb.dct_type), (None, None, None));
    let BMotion::Fields(Directions::Interpolated { forward, backward }) = mb.motion else {
        panic!()
    };
    assert!(forward.references.forward_top_field_reference);
    assert!(!forward.references.forward_bottom_field_reference);
    assert!(!backward.references.backward_top_field_reference);
    assert!(backward.references.backward_bottom_field_reference);
    assert_eq!(forward.vectors[0].horizontal_mv_residual, Some(1));
    assert_eq!(forward.vectors[1].vertical_mv_residual, Some(0));
    assert_eq!(backward.vectors[0].vertical_mv_residual, Some(2));
    assert_eq!(backward.vectors[1].horizontal_mv_residual, Some(3));
    field(&t, &format!("{FIRST}.mb_type"), 59, 2, 1);
    field(
        &t,
        &format!("{FIRST}.forward_motion_vector[0].horizontal_mv_residual"),
        69,
        1,
        1,
    );
    field(
        &t,
        &format!("{FIRST}.backward_motion_vector[1].horizontal_mv_residual"),
        85,
        2,
        3,
    );
    let bad = failure(&raw[..10], &r);
    let n = bad
        .find_by_path(&format!(
            "{FIRST}.backward_motion_vector[0].vertical_mv_residual"
        ))
        .unwrap();
    assert_eq!(n.status, NodeStatus::Truncated);
    assert_eq!(bad.diagnostics[0].span, n.span);
}

#[test]
fn a_direct_delta_ignores_both_range_codes_and_never_reads_field_prediction() {
    let r = reference(layout(8, 16, true, false), true, &[false]);
    let mut bits = prefix(7, 6, true, 5);
    bits.extend([
        (2, 0),
        (1, 1),
        (6, 32),
        (1, 1), // direct, Y0, field DCT
        (3, 2),
        (3, 3),
        (5, 0b01110),
    ]); // delta (+1,-1), LAST 0/+1
    let (pic, t) = picture(&syntax(0xb6, &bits), &r);
    let mb = &pic.packets()[0].macroblocks()[0];
    let b = mb.bidirectional().unwrap();
    assert_eq!(
        (b.cbpb, b.dbquant, b.dct_type),
        (Some(32), None, Some(true))
    );
    assert_eq!((mb.cbpy(), mb.cbpc()), (8, 0));
    let BMotion::Direct(Some(v)) = b.motion else {
        panic!()
    };
    assert_eq!(
        (v.horizontal_mv_data.value(), v.vertical_mv_data.value()),
        (1, -1)
    );
    assert_eq!(
        (v.horizontal_mv_residual, v.vertical_mv_residual),
        (None, None)
    );
    assert!(
        t.find_by_path(&format!("{FIRST}.field_prediction"))
            .is_none()
    );
    field(
        &t,
        &format!("{FIRST}.direct_motion_vector.horizontal_mv_data"),
        67,
        3,
        2,
    );
    field(
        &t,
        &format!("{FIRST}.block[0].coefficient[0].tcoef"),
        73,
        4,
        7,
    );
}

#[test]
fn dbquant_applies_only_to_textured_non_direct_blocks_and_clips() {
    let r = reference(layout(8, 48, false, false), false, &[false; 3]);
    for (q, code, delta, expected) in [
        (1, (2, 2), Dbquant::MinusTwo, 1),
        (13, (1, 0), Dbquant::Unchanged, 13),
        (13, (2, 2), Dbquant::MinusTwo, 11),
        (30, (2, 3), Dbquant::PlusTwo, 31),
    ] {
        let mut bits = prefix(1, 1, false, q);
        bits.extend([
            (2, 0),
            (4, 1),
            (6, 1),
            code,
            (2, 3),
            (5, 0b01111), // Forward Cr
            (2, 0),
            (3, 1),
            (6, 0),
            (2, 3), // Backward, explicit zero CBP
            (1, 1),
        ]);
        let (pic, t) = picture(&syntax(0xb6, &bits), &r);
        let [a, b, c] = pic.packets()[0].macroblocks() else {
            panic!()
        };
        assert_eq!([a, b, c].map(|x| x.quant().get()), [expected; 3]);
        let aa = a.bidirectional().unwrap();
        assert_eq!((aa.dbquant, aa.cbpb), (Some(delta), Some(1)));
        assert!(matches!(aa.motion, BMotion::Frame(Directions::Forward(_))));
        assert_eq!(
            a.blocks()[5].as_ref().unwrap().coefficients()[0]
                .level()
                .get(),
            -1
        );
        let bb = b.bidirectional().unwrap();
        assert_eq!((bb.dbquant, bb.cbpb), (None, Some(0)));
        assert!(matches!(bb.motion, BMotion::Frame(Directions::Backward(_))));
        field(&t, &format!("{FIRST}.dbquant"), 67, code.0.into(), code.1);
    }
}

#[test]
fn resync_addresses_disambiguate_zero_bit_runs_and_validate_both_repeated_ranges() {
    let r = reference(
        layout(8, 64, false, true),
        false,
        &[false, true, true, false],
    );
    for (f, b) in [(1u32, 1u32), (1, 2), (7, 2), (1, 6)] {
        let width = 16 + f.max(b).max(2);
        let sample = |addr, copy| {
            let mut bits = prefix(f.into(), b.into(), false, 5);
            bits.extend([
                (1, 1),
                (8, 0x7f),
                (width, 1),
                (2, addr),
                (5, 9),
                (1, 1),
                (1, 0),
                (1, 1),
                (3, 1),
                (1, 1),
                (2, 2),
                (3, 0),
                (3, f.into()),
                (3, copy),
                (1, 1),
            ]);
            syntax(0xb6, &bits)
        };
        for addr in 1..=3 {
            let raw = sample(addr, b.into());
            let (pic, t) = picture(&raw, &r);
            let [left, right] = pic.packets() else {
                panic!()
            };
            assert_eq!(left.macroblocks().len(), addr as usize);
            assert_eq!(right.macroblocks().len(), 4 - addr as usize);
            assert!(right.macroblocks().iter().all(|m| m.quant().get() == 9));
            field(&t, &format!("{HEADER}.resync_marker"), 64, width.into(), 1);
            let path = format!("{HEADER}.extension.vop_fcode_backward");
            field(&t, &path, 86 + width as usize, 3, b.into());
            for incorrect in [0, u64::from(b % 7 + 1)] {
                let t = failure(&sample(addr, incorrect), &r);
                let node = t.find_by_path(&path).unwrap();
                assert_eq!(node.status, NodeStatus::Invalid);
                assert_eq!(node.span, t.diagnostics[0].span);
            }
            for end in [9, 10] {
                let t = failure(&raw[..end], &r);
                assert_eq!(
                    t.find_by_path(&format!("{HEADER}.resync_marker"))
                        .unwrap()
                        .status,
                    NodeStatus::Truncated
                );
            }
        }
        failure(&sample(0, b.into()), &r);
        let no_skips = reference(layout(8, 64, false, true), false, &[false; 4]);
        let t = failure(&sample(3, b.into()), &no_skips);
        assert_eq!(
            t.find_by_path(&format!("{HEADER}.macroblock_number"))
                .unwrap()
                .status,
            NodeStatus::Invalid
        );
    }
}

#[test]
fn a_zero_bit_run_still_counts_macroblocks_and_validates_the_final_alignment() {
    let vol = super::rectangular_vol(8, 4096, 4096, false, true);
    let layer = super::check(&vol, super::Context::default()).0;
    let ctx = Combined::try_from(super::layer(&layer, 0)).unwrap();
    let count = usize::from(ctx.columns()) * usize::from(ctx.rows());
    let mut bits = predictive::prefix(1, false);
    bits.extend(std::iter::repeat_n((1, 1), count));
    let raw_p = syntax(0xb6, &bits);
    let r =
        FutureReference::try_from(&Picture::decode_with_exact(&raw_p[..], ctx).unwrap()).unwrap();

    let mut raw = syntax(0xb6, &prefix(1, 1, false, 3));
    assert_eq!(raw.len(), 7);
    let result = Picture::inspect_slice_with(&raw, &r);
    assert!(result.tree.output_budget_exhausted);
    let p = result.parsed.unwrap();
    assert_eq!(p.packets()[0].macroblocks().len(), count);
    assert_eq!(p, Picture::decode_with_exact(&raw[..], &r).unwrap());
    drop(p);
    drop(result.tree);
    *raw.last_mut().unwrap() |= 1;
    let t = failure(&raw, &r);
    assert!(!t.output_budget_exhausted);
    assert_eq!(
        t.find_by_path("video_object_plane.coded.video_packet[0].zero_bit")
            .unwrap()
            .status,
        NodeStatus::Invalid
    );
    drop(r);
    // With one coded MB before the skip run, the normal end check
    // must still catch a damaged suffix after exhausting the tree.
    let mut mixed = predictive::prefix(1, false);
    mixed.extend([(4, 7), (2, 3)]);
    mixed.extend(std::iter::repeat_n((1, 1), count - 1));
    let p = syntax(0xb6, &mixed);
    let mixed =
        FutureReference::try_from(&Picture::decode_with_exact(&p[..], ctx).unwrap()).unwrap();
    let mut bits = prefix(1, 1, false, 3);
    bits.push((1, 1));
    let mut invalid = syntax(0xb6, &bits);
    *invalid.last_mut().unwrap() = 0;
    assert!(failure(&invalid, &mixed).output_budget_exhausted);
}

#[test]
fn missing_alignment_cannot_expand_an_implicit_run_or_steal_the_next_coded_bit() {
    let ctx = layout(8, 32, false, false);
    let all = reference(ctx, false, &[true, true]);
    let mixed = reference(ctx, false, &[true, false]);
    let mut bits = prefix(1, 1, false, 3);
    // A one-second offset puts the end of the B header at bit 56.
    bits[1] = (2, 2);
    let mut raw = syntax(0xb6, &bits);
    assert_eq!(raw.pop(), Some(0x7f));
    let t = failure(&raw, &all);
    let root = "video_object_plane.coded.video_packet[0]";
    assert_eq!(
        t.find_by_path(&format!("{root}.zero_bit")).unwrap().status,
        NodeStatus::Truncated
    );
    assert!(t.find_by_path(&format!("{root}.macroblock[1]")).is_none());
    // A one bit can still be a direct MB after a zero-bit skip.
    bits.push((1, 1));
    let (pic, t) = picture(&syntax(0xb6, &bits), &mixed);
    assert_eq!(pic.packets()[0].macroblocks().len(), 2);
    field(&t, &format!("{root}.macroblock[1].modb"), 56, 1, 1);
}

#[test]
fn an_incomplete_packet_address_beside_a_skip_is_truncated_at_the_address() {
    let ctx = layout(8, 256, false, true);
    let mut skipped = [true; 16];
    skipped[0] = false;
    let r = reference(ctx, false, &skipped);
    let mut bits = prefix(6, 1, false, 5);
    bits.extend([(1, 1), (8, 0x7f), (22, 1), (2, 0)]);
    let mut raw = syntax(0xb6, &bits);
    assert_eq!(raw.pop(), Some(0x7f));
    let t = failure(&raw, &r);
    let n = t
        .find_by_path(&format!("{HEADER}.macroblock_number"))
        .unwrap();
    assert_eq!(n.status, NodeStatus::Truncated);
    assert_eq!(n.span.start, BitPos::from_total_bits(0, 86));
    assert_eq!(t.diagnostics[0].span, n.span);
}

#[test]
fn explicit_empty_pattern_skips_quant_and_dct_but_retains_field_prediction() {
    let r = reference(layout(8, 48, true, false), true, &[false; 3]);
    let mut bits = prefix(1, 1, true, 6);
    // Forward fields, backward fields, then bidirectional frame mode.
    for (width, fields) in [(4, true), (3, true), (2, false)] {
        bits.extend([(2, 0), (width, 1), (6, 0), (1, fields.into())]);
        if fields {
            bits.push((2, 1));
        }
        bits.push((4, 15));
    }
    let (p, _) = picture(&syntax(0xb6, &bits), &r);
    let blocks = p.packets()[0].macroblocks();
    let motion = |i: usize| {
        let b = blocks[i].bidirectional().unwrap();
        assert_eq!((b.cbpb, b.dbquant, b.dct_type), (Some(0), None, None));
        b.motion
    };
    assert!(matches!(motion(0), BMotion::Fields(Directions::Forward(_))));
    assert!(matches!(
        motion(1),
        BMotion::Fields(Directions::Backward(_))
    ));
    assert!(matches!(
        motion(2),
        BMotion::Frame(Directions::Interpolated { .. })
    ));
}
