use super::*;
use codec_mpeg_video::visual::{
    DcThreshold,
    picture::{Combined, Dquant, MacroblockType, Picture},
};
use std::num::NonZeroU8;
use wire_codec::SyntaxValue;

// FFmpeg, 16x16 at 25 Hz, -c:v mpeg4 -q:v 3 -threads 1.
// Y quadrants 130, 126, 0, 255, Cb 128, Cr 64.
pub(super) const FLAT: &[u8] = b"\0\0\x01\xb6\x10\x60\x71\xd2\x60\x5f\x40\xff\xe0\x5f\xbf";
pub(super) const DC: (u32, u64) = (16, 0x6dbf); // 011 x 4, 11 x 2
pub(super) const INTRA: (u32, u64) = (6, 0b10_0011); // INTRA, no AC prediction, zero CBPY
const FIRST: &str = "video_object_plane.coded.video_packet[0].macroblock[0]";
const SECOND: &str = "video_object_plane.coded.video_packet[1].header";

pub(super) fn layout(rate: u16, width: u16, interlaced: bool, resync: bool) -> Combined {
    let vol = rectangular_vol(rate, width, 16, interlaced, resync);
    let (packet, _) = check(&vol, Context::default());
    Combined::try_from(layer(&packet, 0)).unwrap()
}

pub(super) fn picture<C: Copy>(raw: &[u8], ctx: C) -> (Picture, SyntaxTree)
where
    Picture: WireDecodeWith<C, Error = codec_mpeg_video::VideoError>
        + WireInspectWith<C, Error = codec_mpeg_video::VideoError>,
{
    let report = Picture::inspect_slice_with(raw, ctx);
    let parsed =
        Picture::decode_with_exact(raw, ctx).unwrap_or_else(|e| panic!("{e:?}: {}", report.tree));
    assert_eq!(report.parsed.unwrap(), parsed);
    assert_eq!(report.tree.coverage().opaque_ranges, 0);
    cover(&report.tree, raw.len());
    (parsed, report.tree)
}

pub(super) fn failure<C: Copy>(raw: &[u8], ctx: C) -> SyntaxTree
where
    Picture: WireDecodeWith<C, Error = codec_mpeg_video::VideoError>
        + WireInspectWith<C, Error = codec_mpeg_video::VideoError>,
{
    let mut input = ByteReader::from_slice(raw);
    let error = Picture::decode_with(&mut input, ctx)
        .unwrap_err()
        .diagnostic()
        .unwrap();
    let (r, tail) = Picture::inspect_prefix_with(Bytes::copy_from_slice(raw), ctx);
    let traced = r.parsed.unwrap_err().diagnostic().unwrap();
    assert_eq!(error.code(), traced.code());
    assert_eq!(error.fields(), traced.fields());
    assert_eq!(input.remaining(), tail.len());
    assert!(!r.tree.diagnostics.is_empty());
    r.tree
}

pub(super) fn prefix(threshold: u64, quant: u64) -> Vec<(u32, u64)> {
    // I-VOP at tick 2 of 8, modulo_time_base = 0.
    vec![
        (2, 0),
        (1, 0),
        (1, 1),
        (3, 2),
        (1, 1),
        (1, 1),
        (3, threshold),
        (5, quant),
    ]
}

#[test]
fn independent_plane_retains_the_header_and_all_six_unaligned_blocks() {
    let ctx = layout(25, 16, false, false);
    let (pic, t) = picture(FLAT, ctx);
    let (cfg, _) = check(
        &rectangular_vol(25, 16, 16, false, false),
        Context::default(),
    );
    let (headers, fast) = check(FLAT, cfg.context());
    assert_eq!(pic.header(), plane(&headers, 0).available().unwrap());
    assert_eq!(fast.coverage().opaque_ranges, 1);
    assert_eq!(pic.packets().len(), 1);
    let packet = &pic.packets()[0];
    assert!(packet.header().is_none());
    assert_eq!(packet.macroblocks().len(), 1);
    let mb = &packet.macroblocks()[0];
    assert_eq!(mb.kind(), MacroblockType::Intra);
    assert_eq!((mb.cbpy(), mb.cbpc(), mb.quant().get()), (0, 0, 3));
    assert_eq!(
        (mb.dquant(), mb.dct_type(), mb.ac_pred_flag()),
        (None, None, false)
    );
    for (block, delta) in mb.blocks().iter().zip([2, -4, -130, 255, 0, -64]) {
        let block = block.as_ref().unwrap();
        assert_eq!(block.dc().unwrap().delta(), delta);
        assert!(block.coefficients().is_empty());
    }
    field(&t, &format!("{FIRST}.mcbpc"), 51, 1, 1);
    field(&t, &format!("{FIRST}.cbpy"), 53, 4, 3);
    field(&t, &format!("{FIRST}.block[0].dc.dct_dc_size"), 57, 2, 2);
    let q = t.find_by_path(&format!("{FIRST}.quant")).unwrap();
    assert_eq!(q.value, SyntaxValue::UInt(3));
    assert_eq!(q.span.wire_bits(), 0);
    for split in 1..FLAT.len() {
        assert_eq!(
            Picture::decode_with_exact(split_at(FLAT, split), ctx).unwrap(),
            pic
        );
    }
    let raw = [FLAT, END].concat();
    let (r, tail) = Picture::inspect_prefix_with(Bytes::from(raw), ctx);
    assert_eq!(r.parsed.unwrap(), pic);
    assert_eq!(&tail[..], END);
}

#[test]
fn running_quantiser_selects_dc_before_dquant_and_clips_at_both_limits() {
    let ctx = layout(8, 32, false, false);
    for (start, code, dquant, end) in [
        (12, 2, Dquant::PlusOne, 13),
        (13, 0, Dquant::MinusOne, 12),
        (31, 3, Dquant::PlusTwo, 31),
        (1, 1, Dquant::MinusTwo, 1),
    ] {
        let mut bits = prefix(1, start);
        bits.extend([(4, 1), (1, 0), (4, 3), (2, code)]);
        if start < 13 {
            bits.push(DC);
        }
        bits.push(INTRA);
        if end < 13 {
            bits.push(DC);
        }
        let (pic, t) = picture(&syntax(0xb6, &bits), ctx);
        let pair = pic.packets()[0].macroblocks();
        assert_eq!(pair.len(), 2);
        assert_eq!(pair[0].kind(), MacroblockType::IntraQuant);
        assert_eq!(pair[0].dquant(), Some(dquant));
        field(&t, &format!("{FIRST}.dquant"), 58, 2, code);
        for (mb, dc) in pair.iter().zip([start < 13, end < 13]) {
            assert_eq!(mb.quant().get(), end);
            assert!(mb.blocks().iter().all(|b| b.is_some() == dc));
        }
    }
    for (index, switch) in [32, 13, 15, 17, 19, 21, 23, 1].into_iter().enumerate() {
        let threshold = DcThreshold::try_from(index as u8).unwrap();
        assert_eq!(u8::from(threshold), index as u8);
        for q in 1..=31 {
            assert_eq!(
                threshold.separate_dc(NonZeroU8::new(q).unwrap()),
                q < switch
            );
        }
    }
    assert!(DcThreshold::try_from(8).is_err());
    assert!(Dquant::try_from(4).is_err());
}

#[test]
fn interlaced_texture_keeps_sparse_indices_and_original_patterns() {
    let mut bits = prefix(7, 5);
    bits.splice(7..7, [(1, 1), (1, 0)]); // top first, default scan
    bits.extend([(3, 1), (1, 1), (4, 0b1001), (1, 1)]); // Cr, AC prediction, Y2/Y3, field DCT
    bits.extend([(5, 0b01110), (5, 0b01111), (5, 0b01110)]);
    let (pic, t) = picture(&syntax(0xb6, &bits), layout(8, 16, true, false));
    let mb = &pic.packets()[0].macroblocks()[0];
    assert!(mb.ac_pred_flag());
    assert_eq!((mb.cbpy(), mb.cbpc(), mb.dct_type()), (3, 1, Some(true)));
    assert_eq!(
        mb.blocks().each_ref().map(|b| b.as_ref().map(|v| {
            assert!(v.dc().is_none());
            v.coefficients()[0].level().get()
        })),
        [None, None, Some(1), Some(-1), None, Some(1)]
    );
    field(
        &t,
        &format!("{FIRST}.block[5].coefficient[0].tcoef"),
        70,
        4,
        7,
    );
}

pub(super) fn resynchronised(hec: bool) -> Vec<u8> {
    let mut bits = prefix(1, 14);
    // First MB has no DC. One stuffing MB ends on a byte boundary.
    bits.extend([
        INTRA,
        (9, 1),
        (8, 0x7f),
        (17, 1),
        (1, 1),
        (5, 10),
        (1, hec.into()),
    ]);
    if hec {
        bits.extend([(1, 0), (1, 1), (3, 2), (1, 1), (2, 0), (3, 1)]);
    }
    bits.extend([INTRA, DC]); // packet quant 10 restores separate DC
    syntax(0xb6, &bits)
}

#[test]
fn a_resynchronisation_marker_resets_the_switch_without_counting_stuffing() {
    let ctx = layout(8, 32, false, true);
    for hec in [false, true] {
        let raw = resynchronised(hec);
        let (pic, t) = picture(&raw, ctx);
        assert_eq!(pic.packets().len(), 2);
        let one = &pic.packets()[0];
        let two = &pic.packets()[1];
        assert_eq!((one.macroblocks().len(), two.macroblocks().len()), (1, 1));
        assert!(one.macroblocks()[0].blocks().iter().all(Option::is_none));
        assert!(two.macroblocks()[0].blocks().iter().all(Option::is_some));
        assert_eq!(two.macroblocks()[0].quant().get(), 10);
        let header = two.header().unwrap();
        assert_eq!(
            (header.macroblock_number, header.quant_scale.get()),
            (1, 10)
        );
        assert_eq!(header.extension.is_some(), hec);
        field(&t, &format!("{SECOND}.resync_marker"), 72, 17, 1);
        field(&t, &format!("{SECOND}.macroblock_number"), 89, 1, 1);
        field(&t, &format!("{SECOND}.quant_scale"), 90, 5, 10);
        if let Some(e) = header.extension {
            assert_eq!((e.modulo_time_base, e.vop_time_increment), (0, 2));
            assert_eq!(e.vop_coding_type, CodingType::Intra);
            assert_eq!(e.intra_dc_vlc_thr, DcThreshold::At13);
            field(
                &t,
                &format!("{SECOND}.extension.intra_dc_vlc_thr"),
                104,
                3,
                1,
            );
        }
        for split in 1..raw.len() {
            assert_eq!(
                Picture::decode_with_exact(split_at(&raw, split), ctx).unwrap(),
                pic
            );
        }
        failure(&raw, layout(8, 32, false, false));
    }
}

#[test]
fn packet_diagnostics_reject_overlaps_zero_quant_and_conflicting_header_copies() {
    let ctx = layout(8, 32, false, true);
    for (bit, name) in [
        (89, "macroblock_number"),
        (90, "quant_scale"),
        (96, "extension.modulo_time_base"),
        (97, "extension.marker_bit"),
        (100, "extension.vop_time_increment"),
        (103, "extension.vop_coding_type"),
        (106, "extension.intra_dc_vlc_thr"),
    ] {
        let mut raw = resynchronised(true);
        if bit == 90 {
            raw[11] &= 0xc1;
        } else {
            raw[bit / 8] ^= 0x80 >> (bit % 8);
        }
        let t = failure(&raw, ctx);
        let n = t
            .find_by_path(&format!("{SECOND}.{name}"))
            .unwrap_or_else(|| panic!("{t}"));
        assert_eq!(n.status, NodeStatus::Invalid, "{name}: {t}");
        assert_eq!(n.span, t.diagnostics[0].span);
    }
}

#[test]
fn no_packet_for_an_uncoded_vop_and_no_consumption_of_the_next_prefix() {
    let ctx = layout(8, 16, false, false);
    let uncoded = syntax(0xb6, &[(2, 1), (1, 0), (1, 1), (3, 1), (1, 1), (1, 0)]);
    let (pic, _) = picture(&uncoded, ctx);
    assert!(pic.packets().is_empty());
    assert!(pic.header().coded.is_none());
    let vol = check(VOL, Context::default()).0;
    let other = Combined::try_from(layer(&vol, 0)).unwrap();
    let err = Picture::decode_with_exact(B, other).unwrap_err();
    assert_eq!(err.diagnostic().unwrap().code(), "mpeg_video.missing");
    failure(B, other);
    // The P fixture contains the header and only a prefix of its texture.
    failure(P, other);
    failure(GOV, ctx);
    let ctx = layout(25, 16, false, false);
    for len in 0..FLAT.len() {
        let t = failure(&FLAT[..len], ctx);
        if len > 6 {
            assert!(
                t.nodes.iter().any(|n| n.status == NodeStatus::Truncated),
                "{len}: {t}"
            );
        }
    }
    let with_next = [&FLAT[..FLAT.len() - 1], END].concat();
    let (report, tail) = Picture::inspect_prefix_with(Bytes::from(with_next), ctx);
    assert!(report.parsed.is_err());
    assert_eq!(&tail[..], END);
    // Ordinary next_start_code() has no trailing zero bytes, unlike Studio.
    for extra in [0, 0x7f] {
        failure(&[FLAT, &[extra], END].concat(), ctx);
    }
}

#[test]
fn partitioned_and_unavailable_layers_are_rejected_before_the_vop() {
    let mut vol = layer(&check(&simple_clock(8), Context::default()).0, 0).clone();
    let Section::Parsed(ref mut v) = vol.body else {
        panic!()
    };
    let Section::Parsed(ref mut r) = v.rectangle else {
        panic!()
    };
    let Section::Parsed(ref mut tools) = r.tools else {
        panic!()
    };
    let Section::Parsed(ref mut flags) = tools.resilience else {
        panic!()
    };
    flags.reversible_vlc = Some(false);
    let error = Combined::try_from(&vol).unwrap_err();
    assert_eq!(error.diagnostic().unwrap().code(), "mpeg_video.unsupported");
    let studio = syntax(
        0x20,
        &[
            (1, 0),
            (8, u8::from(LayerType::SimpleStudio).into()),
            (1, 1),
        ],
    );
    let error = Combined::try_from(layer(&check(&studio, Context::default()).0, 0)).unwrap_err();
    assert_eq!(
        error.diagnostic().unwrap().code(),
        "mpeg_video.deferred_layer"
    );
}

#[test]
fn resync_alignment_uses_one_to_eight_bits_and_the_picture_address_width() {
    let ctx = layout(8, 33, false, true);
    assert_eq!(ctx.columns(), 3);
    for count in 0..8 {
        let mut bits = prefix(7, 3);
        bits.push(INTRA);
        bits.extend(std::iter::repeat_n((9, 1), count));
        let padding = 8 - (23 + count as u32 * 9) % 8;
        bits.push((padding, (1 << (padding - 1)) - 1));
        bits.extend([(17, 1), (2, 1), (5, 9), (1, 0), INTRA, INTRA]);
        let (pic, t) = picture(&syntax(0xb6, &bits), ctx);
        assert_eq!(pic.packets().len(), 2);
        assert_eq!(pic.packets()[1].macroblocks().len(), 2);
        let start = 32 + 23 + 9 * count + padding as usize;
        field(&t, &format!("{SECOND}.macroblock_number"), start + 17, 2, 1);
        let address = bits.len() - 5;
        bits[address] = (2, 2);
        // A start at address 2 would leave a hole in the raster.
        let bad = failure(&syntax(0xb6, &bits), ctx);
        assert_eq!(
            bad.find_by_path(&format!("{SECOND}.macroblock_number"))
                .unwrap()
                .status,
            NodeStatus::Invalid
        );
    }
}

#[test]
fn bounded_stuffing_does_not_mutate_quant_or_mask_errors_after_tree_exhaustion() {
    let vol = rectangular_vol(8, 1024, 1024, false, false);
    let ctx = Combined::try_from(layer(&check(&vol, Context::default()).0, 0)).unwrap();
    let mut bits = prefix(0, 2);
    bits.extend(std::iter::repeat_n((9, 1), 65_536));
    for _ in 0..64 * 64 {
        bits.extend([INTRA, DC]);
    }
    let raw = syntax(0xb6, &bits);
    let report = Picture::inspect_slice_with(&raw, ctx);
    assert!(report.tree.output_budget_exhausted);
    let pic = report.parsed.unwrap();
    assert_eq!(pic, Picture::decode_with_exact(&raw[..], ctx).unwrap());
    assert_eq!(pic.packets()[0].macroblocks()[0].quant().get(), 2);
    drop(report.tree);
    drop(pic);
    bits.push((9, 1));
    let raw = syntax(0xb6, &bits);
    let report = Picture::inspect_slice_with(&raw, ctx);
    assert!(report.tree.output_budget_exhausted);
    let err = report.parsed.unwrap_err().diagnostic().unwrap();
    assert_eq!(err.code(), "mpeg_video.limit");
    assert_eq!(
        Picture::decode_with_exact(&raw[..], ctx)
            .unwrap_err()
            .diagnostic()
            .unwrap()
            .fields(),
        err.fields()
    );
}

#[test]
fn a_partial_stuffing_code_after_the_header_is_truncated_not_an_impossible_mcbpc() {
    let ctx = layout(8, 16, false, false);
    let mut bits = prefix(0, 2);
    bits.push((7, 0));
    let mut raw = syntax(0xb6, &bits);
    assert_eq!(raw.pop(), Some(0x7f));
    let t = failure(&raw, ctx);
    let node = t
        .nodes
        .iter()
        .find(|node| node.span == t.diagnostics[0].span && node.status == NodeStatus::Truncated)
        .unwrap_or_else(|| panic!("{t}"));
    assert_eq!(node.span.start, BitPos::from_total_bits(0, 49));
    assert_eq!(node.span.wire_bits(), 7);
}

#[test]
fn packet_marker_cut_short_at_a_byte_boundary_is_not_texture() {
    for n in 0..8 {
        let ctx = layout(8, 32, false, true);
        let mut bits = prefix(7, 2);
        bits.push(INTRA);
        bits.extend(std::iter::repeat_n((9, 1), n));
        let padding = 8 - (23 + 9 * n as u32) % 8;
        bits.push((padding, (1 << (padding - 1)) - 1));
        let marker = (32 + 23 + 9 * n + padding as usize) / 8;
        bits.extend([(17, 1), (1, 1), (5, 5), (1, 0), INTRA]);
        let raw = syntax(0xb6, &bits);
        picture(&raw, ctx);
        for extra in [1, 2] {
            let t = failure(&raw[..marker + extra], ctx);
            let node = t
                .find_by_path(&format!("{SECOND}.resync_marker"))
                .unwrap_or_else(|| panic!("{n}: {t}"));
            assert_eq!(node.status, NodeStatus::Truncated);
            assert_eq!(node.span.start, BitPos::from_byte(marker));
            assert_eq!(node.span.end, BitPos::from_byte(marker + extra));
            assert_eq!(node.span, t.diagnostics[0].span);
        }
    }
}

#[test]
fn aligned_coded_plane_without_a_single_macroblock_bit_is_truncated() {
    let mut raw = syntax(
        0xb6,
        &[
            (2, 0),
            (1, 0),
            (1, 1),
            (10, 0),
            (1, 1),
            (1, 1),
            (3, 0),
            (5, 4),
        ],
    );
    assert_eq!(raw.pop(), Some(0x7f));
    let ctx = layout(1000, 16, false, false);
    let t = failure(&raw, ctx);
    let n = t
        .find_by_path(&format!("{FIRST}.mcbpc"))
        .unwrap_or_else(|| panic!("{t}"));
    assert_eq!(n.status, NodeStatus::Truncated);
    assert_eq!(n.span.start, BitPos::from_byte(raw.len()));
    assert_eq!(n.span.wire_bits(), 0);
    let cfg = check(
        &rectangular_vol(1000, 16, 16, false, false),
        Context::default(),
    )
    .0;
    let fast = rejected(&raw, cfg.context());
    let n = fast
        .find_by_path("unit[0].video_object_plane.coded.macroblocks")
        .unwrap();
    assert_eq!(n.status, NodeStatus::Truncated);
    assert_eq!(n.span.wire_bits(), 0);
}

#[test]
fn a_parsed_section_alone_cannot_override_the_layer_discriminants() {
    let vol = layer(&check(VOL, Context::default()).0, 0).clone();
    let assert_deferred = |v: &Layer, why| {
        assert!(
            matches!(Combined::try_from(v), Err(codec_mpeg_video::VideoError::DeferredLayer{reason}) if reason==why)
        );
    };
    for (kind, reason) in [
        (LayerType::SimpleStudio, DeferredReason::Studio),
        (LayerType::CoreStudio, DeferredReason::Studio),
        (
            LayerType::FineGranularityScalable,
            DeferredReason::Scalability,
        ),
        (
            LayerType::try_from(0xff).unwrap(),
            DeferredReason::UnknownLayer,
        ),
    ] {
        let mut v = vol.clone();
        v.video_object_type_indication = kind;
        assert_deferred(&v, reason);
    }
    for (version, reason) in [
        (LayerVersion::Studio, DeferredReason::Studio),
        (
            LayerVersion::try_from(3).unwrap(),
            DeferredReason::UnknownLayer,
        ),
    ] {
        let mut v = vol.clone();
        v.identifier.as_mut().unwrap().video_object_layer_verid = version;
        assert_deferred(&v, reason);
    }
    let mut v = vol.clone();
    let Section::Parsed(ref mut body) = v.body else {
        panic!()
    };
    body.video_object_layer_shape = codec_mpeg_video::visual::codes::Shape::Binary;
    assert_deferred(&v, DeferredReason::NonRectangular);
    let mut v = vol;
    let Section::Parsed(ref mut body) = v.body else {
        panic!()
    };
    let Section::Parsed(ref mut rect) = body.rectangle else {
        panic!()
    };
    rect.sprite_enable = codec_mpeg_video::visual::codes::Sprite::GlobalMotion;
    assert_deferred(&v, DeferredReason::Sprite);
}
