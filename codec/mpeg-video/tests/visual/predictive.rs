use super::{
    pictures::{failure, layout, picture},
    split_at,
    support::field,
    syntax,
};
use codec_mpeg_video::visual::picture::{Dquant, ForwardMotion, MacroblockType, Picture};
use wire_codec::{BitHit, BitPos, NodeStatus, SyntaxTree, SyntaxValue, WireDecodeWith};

pub(super) const THIRD: &[u8] = b"\0\0\x01\xb6\x55\x80\xcb\x86\xbe";
const FIRST: &str = "video_object_plane.coded.video_packet[0].macroblock[0]";
const HEADER: &str = "video_object_plane.coded.video_packet[1].header";

fn flag(t: &SyntaxTree, path: &str, offset: usize, value: bool) {
    let n = t
        .find_by_path(path)
        .unwrap_or_else(|| panic!("{path}: {t}"));
    assert_eq!(n.value, SyntaxValue::Bool(value));
    assert_eq!(n.span.start, BitPos::from_total_bits(0, offset));
    assert_eq!(n.span.wire_bits(), 1);
    assert_eq!(t.node_at_bit(n.span.start), BitHit::Node(n.id));
}

// P-VOP, tick 2/8, rounding type 0, no separate intra DC, quant 5.
pub(super) fn prefix(fcode: u64, interlaced: bool) -> Vec<(u32, u64)> {
    let mut bits = vec![
        (2, 1),
        (1, 0),
        (1, 1),
        (3, 2),
        (1, 1),
        (1, 1),
        (1, 0),
        (3, 7),
    ];
    if interlaced {
        bits.extend([(1, 1), (1, 0)]);
    }
    bits.extend([(5, 5), (3, fcode)]);
    bits
}

#[test]
fn independent_motion_words_survive_every_buffer_split() {
    // FFmpeg, 32x16, 8 Hz, -c:v mpeg4 -q:v 3 -bf 0 -flags +mv4.
    // Third VOP, a vertical bar moving two pixels to the left.
    let raw = THIRD;
    let ctx = layout(8, 32, false, false);
    let (pic, t) = picture(raw, ctx);
    let mbs = pic.packets()[0].macroblocks();
    assert_eq!(mbs.len(), 2);
    for (mb, dx) in mbs.iter().zip([4, 0]) {
        assert_eq!(
            (mb.kind(), mb.cbpy(), mb.cbpc()),
            (MacroblockType::Inter, 0, 0)
        );
        assert!(mb.blocks().iter().all(Option::is_none));
        let Some(ForwardMotion::Frame(v)) = mb.forward() else {
            panic!()
        };
        assert_eq!(
            (v.horizontal_mv_data.value(), v.vertical_mv_data.value()),
            (dx, 0)
        );
        assert_eq!(
            (v.horizontal_mv_residual, v.vertical_mv_residual),
            (None, None)
        );
    }
    flag(&t, &format!("{FIRST}.not_coded"), 53, false);
    field(&t, &format!("{FIRST}.mcbpc"), 54, 1, 1);
    field(&t, &format!("{FIRST}.cbpy"), 55, 2, 3);
    field(
        &t,
        &format!("{FIRST}.motion_vector[0].horizontal_mv_data"),
        57,
        7,
        6,
    );
    field(
        &t,
        &format!("{FIRST}.motion_vector[0].vertical_mv_data"),
        64,
        1,
        1,
    );
    for i in 1..raw.len() {
        assert_eq!(
            Picture::decode_with_exact(split_at(raw, i), ctx).unwrap(),
            pic
        );
        failure(&raw[..i], ctx);
    }
}

#[test]
fn field_prediction_orders_both_selectors_before_motion_and_optional_residuals() {
    let mut bits = prefix(7, true);
    bits.extend([
        (1, 0),
        (1, 1),
        (2, 3), // INTER with zero CBP, no dct_type
        (1, 1),
        (1, 1),
        (1, 0), // field prediction, bottom then top
        (13, 5),
        (6, 63),
        (1, 1), // -32, 0
        (1, 1),
        (13, 4),
        (6, 3), // 0, +32
    ]);
    let raw = syntax(0xb6, &bits);
    let ctx = layout(8, 16, true, false);
    let (pic, t) = picture(&raw, ctx);
    let mb = &pic.packets()[0].macroblocks()[0];
    assert_eq!(mb.dct_type(), None);
    let Some(ForwardMotion::Fields {
        references,
        vectors: [top, bottom],
    }) = mb.forward()
    else {
        panic!()
    };
    assert!(references.forward_top_field_reference);
    assert!(!references.forward_bottom_field_reference);
    assert_eq!(
        (top.horizontal_mv_data.value(), top.horizontal_mv_residual),
        (-32, Some(63))
    );
    assert_eq!(
        (bottom.vertical_mv_data.value(), bottom.vertical_mv_residual),
        (32, Some(3))
    );
    assert_eq!(
        (top.vertical_mv_residual, bottom.horizontal_mv_residual),
        (None, None)
    );
    flag(&t, &format!("{FIRST}.field_prediction"), 59, true);
    flag(
        &t,
        &format!("{FIRST}.forward_top_field_reference"),
        60,
        true,
    );
    flag(
        &t,
        &format!("{FIRST}.forward_bottom_field_reference"),
        61,
        false,
    );
    field(
        &t,
        &format!("{FIRST}.motion_vector[0].horizontal_mv_data"),
        62,
        13,
        5,
    );
    field(
        &t,
        &format!("{FIRST}.motion_vector[0].horizontal_mv_residual"),
        75,
        6,
        63,
    );
    field(
        &t,
        &format!("{FIRST}.motion_vector[1].vertical_mv_residual"),
        96,
        6,
        3,
    );
    for (end, path) in [
        (10, "motion_vector[0].horizontal_mv_residual"),
        (12, "motion_vector[1].vertical_mv_residual"),
    ] {
        let t = failure(&raw[..end], ctx);
        let n = t
            .find_by_path(&format!("{FIRST}.{path}"))
            .unwrap_or_else(|| panic!("{t}"));
        assert_eq!(n.status, NodeStatus::Truncated);
        assert_eq!(n.span, t.diagnostics[0].span);
    }
}

#[test]
fn four_vectors_precede_inter_texture_without_a_field_prediction_bit() {
    let mut bits = prefix(1, true);
    bits.extend([
        (1, 0),
        (3, 2),
        (4, 0b1011),
        (1, 1), // INTER4V, Y0, field DCT
        (2, 3),
        (4, 0b0101),
        (4, 0b1011),
        (2, 3), // 0/0, +1/0, 0/-1, 0/0
        (9, 0b000011001),
        (1, 1), // inter LAST, run 0, level -2
    ]);
    let (pic, t) = picture(&syntax(0xb6, &bits), layout(8, 16, true, false));
    let mb = &pic.packets()[0].macroblocks()[0];
    assert_eq!(
        (mb.kind(), mb.cbpy(), mb.dct_type()),
        (MacroblockType::Inter4V, 8, Some(true))
    );
    let Some(ForwardMotion::Four(v)) = mb.forward() else {
        panic!()
    };
    assert_eq!(
        v.map(|v| (v.horizontal_mv_data.value(), v.vertical_mv_data.value())),
        [(0, 0), (1, 0), (0, -1), (0, 0)]
    );
    let c = &mb.blocks()[0].as_ref().unwrap().coefficients()[0];
    assert_eq!((c.last(), c.run(), c.level().get()), (true, 0, -2));
    assert!(
        t.find_by_path(&format!("{FIRST}.field_prediction"))
            .is_none()
    );
    field(
        &t,
        &format!("{FIRST}.motion_vector[3].vertical_mv_data"),
        75,
        1,
        1,
    );
    field(
        &t,
        &format!("{FIRST}.block[0].coefficient[0].tcoef"),
        76,
        9,
        25,
    );
}

#[test]
fn skipped_and_intra_macroblocks_do_not_read_motion_or_reset_quant() {
    let mut bits = prefix(1, false);
    bits.extend([
        (1, 0),
        (3, 3),
        (2, 3),
        (2, 3),
        (2, 3), // INTER+Q, zero CBP, +2, (0,0)
        (1, 1), // skipped
        (1, 0),
        (5, 3),
        (1, 1),
        (4, 3), // INTRA, AC prediction, zero CBP
        (1, 0),
        (9, 2),
        (1, 0),
        (4, 3),
        (2, 0), // INTRA+Q, both chroma blocks, -1
        (5, 0b01110),
        (5, 0b01111),
    ]);
    let (pic, t) = picture(&syntax(0xb6, &bits), layout(8, 64, false, false));
    let [inter, skip, intra, last] = pic.packets()[0].macroblocks() else {
        panic!()
    };
    assert_eq!(
        (inter.kind(), inter.dquant()),
        (MacroblockType::InterQuant, Some(Dquant::PlusTwo))
    );
    assert_eq!(skip.kind(), MacroblockType::Skipped);
    assert_eq!((skip.quant().get(), skip.cbpc(), skip.cbpy()), (7, 0, 0));
    assert_eq!(
        (intra.kind(), intra.quant().get(), intra.ac_pred_flag()),
        (MacroblockType::Intra, 7, true)
    );
    assert_eq!(
        (last.kind(), last.quant().get(), last.cbpc()),
        (MacroblockType::IntraQuant, 6, 3)
    );
    assert!(last.blocks()[4..].iter().all(Option::is_some));
    assert!([skip, intra, last].iter().all(|mb| mb.forward().is_none()));
    let path = "video_object_plane.coded.video_packet[0].macroblock[1]";
    flag(&t, &format!("{path}.not_coded"), 63, true);
    assert!(t.find_by_path(&format!("{path}.mcbpc")).is_none());
}

#[test]
fn predictive_stuffing_and_resync_depend_on_the_forward_range() {
    let ctx = layout(8, 32, false, true);
    for fcode in 1..=7 {
        let width = 16 + fcode as usize;
        let packet = |copy| {
            let mut bits = prefix(fcode, false);
            bits.extend([
                (1, 1),
                (10, 1),
                (8, 0x7f), // skipped, stuffing, alignment
                (width as u32, 1),
                (1, 1),
                (5, 9),
                (1, 1), // resync at MB 1 and HEC
                (1, 0),
                (1, 1),
                (3, 2),
                (1, 1),
                (2, 1),
                (3, 7),
                (3, copy),
                (1, 1), // skipped
            ]);
            syntax(0xb6, &bits)
        };
        let raw = packet(fcode);
        let (pic, t) = picture(&raw, ctx);
        assert_eq!(pic.packets().len(), 2);
        let second = &pic.packets()[1];
        assert_eq!(second.macroblocks()[0].quant().get(), 9);
        let hec = second.header().unwrap().extension.unwrap();
        assert_eq!(hec.vop_fcode_forward.unwrap().get(), fcode as u8);
        field(&t, &format!("{HEADER}.resync_marker"), 72, width as u64, 1);
        let path = format!("{HEADER}.extension.vop_fcode_forward");
        field(&t, &path, 72 + width + 18, 3, fcode);
        for bad in [0, fcode % 7 + 1] {
            let t = failure(&packet(bad), ctx);
            let n = t.find_by_path(&path).unwrap_or_else(|| panic!("{t}"));
            assert_eq!(n.status, NodeStatus::Invalid);
            assert_eq!(n.span, t.diagnostics[0].span);
        }
        for end in [10, 11] {
            let t = failure(&raw[..end], ctx);
            let marker = t
                .find_by_path(&format!("{HEADER}.resync_marker"))
                .unwrap_or_else(|| panic!("{t}"));
            assert_eq!(marker.status, NodeStatus::Truncated);
        }
    }
}

#[test]
fn a_partial_predictive_stuffing_word_is_distinct_from_a_long_mcbpc() {
    let ctx = layout(8, 48, false, false);
    let mut bits = prefix(1, false);
    bits.extend([(2, 3), (9, 0)]); // two skips and all but the last bit of stuffing
    let mut raw = syntax(0xb6, &bits);
    assert_eq!(raw.pop(), Some(0x7f));
    let t = failure(&raw, ctx);
    let n = t
        .find_by_path("video_object_plane.coded.video_packet[0].macroblock_stuffing")
        .unwrap_or_else(|| panic!("{t}"));
    assert_eq!(n.status, NodeStatus::Truncated);
    assert_eq!(n.span.start, BitPos::from_total_bits(0, 55));
    assert_eq!(n.span.wire_bits(), 9);

    // The H.263+ INTER4V+Q extension is not a Visual MCBPC.
    let mut bits = prefix(1, false);
    bits.extend([(1, 0), (11, 2), (2, 3), (2, 2), (8, 255)]);
    let t = failure(&syntax(0xb6, &bits), layout(8, 16, false, false));
    let n = t
        .find_by_path(&format!("{FIRST}.mcbpc"))
        .unwrap_or_else(|| panic!("{t}"));
    assert_eq!(n.status, NodeStatus::Invalid);
    assert_eq!(n.span, t.diagnostics[0].span);
}

#[test]
fn truncated_marker_and_trailing_zero_take_precedence_over_partial_stuffing() {
    for skips in 1..=8 {
        let mut bits = prefix(1, false);
        bits.push((skips, (1 << skips) - 1));
        let padding = 8 - (21 + skips) % 8;
        bits.push((padding, (1 << (padding - 1)) - 1));
        let byte = (32 + 21 + skips + padding) as usize / 8;
        let address_bits = u32::BITS - skips.leading_zeros();
        bits.extend([
            (17, 1),
            (address_bits, skips.into()),
            (5, 7),
            (1, 0),
            (1, 1),
        ]);
        let raw = syntax(0xb6, &bits);
        let ctx = layout(8, 16 * (skips as u16 + 1), false, true);
        picture(&raw, ctx);
        for extra in [1, 2] {
            let t = failure(&raw[..byte + extra], ctx);
            let marker = t
                .find_by_path(&format!("{HEADER}.resync_marker"))
                .unwrap_or_else(|| panic!("{skips}: {t}"));
            assert_eq!(marker.status, NodeStatus::Truncated);
            assert_eq!(marker.span.start, BitPos::from_byte(byte));
            assert_eq!(marker.span.end, BitPos::from_byte(byte + extra));
            assert_eq!(marker.span, t.diagnostics[0].span);
        }
    }
    let ctx = layout(8, 32, false, false);
    let mut bits = prefix(1, false);
    bits.push((2, 3));
    let mut raw = syntax(0xb6, &bits);
    picture(&raw, ctx);
    raw.push(0);
    assert!(matches!(
        Picture::decode_with_exact(raw.as_slice(), ctx),
        Err(codec_mpeg_video::VideoError::Invalid {
            field: "stuffing_bytes",
            value: 1
        })
    ));
    failure(&raw, ctx);
}
