#[path = "visual/access.rs"]
mod access;
#[cfg(feature = "decode")]
#[path = "visual/b_frames.rs"]
mod b_frames;
#[path = "visual/bidirectional.rs"]
mod bidirectional;
#[cfg(feature = "decode")]
#[path = "visual/inter.rs"]
mod inter;
#[cfg(feature = "decode")]
#[path = "visual/intra.rs"]
mod intra;
#[path = "visual/page.rs"]
mod page;
#[path = "visual/pictures.rs"]
mod pictures;
#[path = "visual/predictive.rs"]
mod predictive;
#[cfg(feature = "decode")]
#[path = "visual/samples.rs"]
mod samples;
mod support;

use bytes::Bytes;
use codec_mpeg_video::visual::{
    CodingType, Context, DeferredReason, Header, Headers, Layer, Plane, ProfileLevel, Section,
    StartCode,
    codes::{
        AspectRatio, ChromaFormat, ColourPrimaries, LayerType, LayerVersion, MatrixCoefficients,
        ObjectType, TransferCharacteristics,
    },
};
use support::{cover, field, split_at};
use wire_codec::{
    BitHit, BitPos, BitWrite, ByteReader, MsbBitWriter, NodeStatus, SyntaxTree, WireDecodeWith,
    WireInspectWith,
};
use yams_diagnostics::Diagnostic;

// Independent header bytes from FFmpeg, testsrc2=s=160x96:r=12:d=0.5,
// -c:v mpeg4 -bf 2 -g 10 -q:v 5. Only the first coded bytes of each
// plane are needed to check the boundary with the next syntax layer.
const SEQUENCE: &[u8] = b"\0\0\x01\xb0\xf1";
const VISUAL: &[u8] = b"\0\0\x01\xb5\xa9\x13";
const OBJECT: &[u8] = b"\0\0\x01\0";
const VOL: &[u8] = b"\0\0\x01\x20\x08\xd4\x8d\x08\0\x65\x05\x04\x0c\x14\x18\x3f";
// The same rectangular layer as VOL, without its version and priority.
const INHERITED: &[u8] = b"\0\0\x01\x20\x08\x84\x40\x03\x28\x28\x20\x60\xa0\xc1";
const GOV: &[u8] = b"\0\0\x01\xb3\0\x10\x07";
const I: &[u8] = b"\0\0\x01\xb6\x10\xc1\x5b\x08";
const P: &[u8] = b"\0\0\x01\xb6\x53\xe0\xa4\x29";
const B: &[u8] = b"\0\0\x01\xb6\x91\xc1\x49\x3b";
const USER: &[u8] = b"\0\0\x01\xb2test";
const END: &[u8] = b"\0\0\x01\xb1";

fn check(raw: &[u8], ctx: Context) -> (Headers, SyntaxTree) {
    let r = Headers::inspect_slice_with(raw, ctx);
    let decoded =
        Headers::decode_with_exact(raw, ctx).unwrap_or_else(|e| panic!("{e:?}: {}", r.tree));
    assert_eq!(r.parsed.unwrap(), decoded);
    cover(&r.tree, raw.len());
    (decoded, r.tree)
}

fn rejected(raw: &[u8], ctx: Context) -> SyntaxTree {
    let mut reader = ByteReader::from_slice(raw);
    let plain = Headers::decode_with(&mut reader, ctx)
        .unwrap_err()
        .diagnostic()
        .unwrap();
    let (report, tail) = Headers::inspect_prefix_with(Bytes::copy_from_slice(raw), ctx);
    let traced = report.parsed.unwrap_err().diagnostic().unwrap();
    assert_eq!(reader.remaining(), tail.len());
    assert_eq!(plain.code(), traced.code());
    assert_eq!(plain.fields(), traced.fields());
    assert!(!report.tree.diagnostics.is_empty());
    report.tree
}

fn layer(packet: &Headers, index: usize) -> &Layer {
    let Header::Layer(value) = &packet.units()[index].header else {
        panic!()
    };
    value
}
fn plane(packet: &Headers, index: usize) -> &Section<Plane> {
    let Header::Plane(value) = &packet.units()[index].header else {
        panic!()
    };
    value
}

#[test]
fn configuration_and_decode_order_have_independent_physical_coordinates() {
    let raw = [SEQUENCE, VISUAL, OBJECT, VOL, USER].concat();
    let (description, tree) = check(&raw, Context::default());
    let ctx = description.context();
    assert_eq!(ctx.profile(), Some(ProfileLevel::AdvancedSimpleL1));
    assert_eq!(ctx.resolution().unwrap().ticks_per_second(), 12);
    assert_eq!(ctx.resolution().unwrap().increment_bits(), 4);
    let Header::VisualObject(Section::Parsed(object)) = &description.units()[1].header else {
        panic!()
    };
    assert_eq!(object.visual_object_type, ObjectType::Video);
    assert_eq!(
        object.identifier.unwrap().visual_object_priority,
        codec_mpeg_video::visual::codes::Priority::Highest
    );
    assert!(object.signal.is_none());
    let vol = layer(&description, 3);
    assert_eq!(vol.video_object_type_indication, LayerType::AdvancedSimple);
    let params = vol.body.available().unwrap();
    assert_eq!(
        vol.identifier.unwrap().video_object_layer_verid,
        LayerVersion::Five
    );
    assert_eq!(params.aspect_ratio_info, AspectRatio::Square);
    assert_eq!(params.control.unwrap().chroma_format, ChromaFormat::Yuv420);
    assert!(!params.control.unwrap().low_delay);
    let rect = params.rectangle.available().unwrap();
    assert!(!rect.interlaced);
    assert_eq!(
        (
            rect.video_object_layer_width.get(),
            rect.video_object_layer_height.get()
        ),
        (160, 96)
    );
    assert_eq!(tree.coverage().opaque_ranges, 1);
    assert_eq!(description.units()[4].header, Header::UserData(35..39));
    field(
        &tree,
        "unit[0].visual_object_sequence.profile_and_level_indication",
        32,
        8,
        0xf1,
    );
    field(&tree, "unit[1].visual_object.visual_object_type", 80, 4, 1);
    field(
        &tree,
        "unit[3].video_object_layer.video_object_type_indication",
        153,
        8,
        17,
    );
    field(
        &tree,
        "unit[3].video_object_layer.video_layer.timing.vop_time_increment_resolution",
        181,
        16,
        12,
    );
    field(
        &tree,
        "unit[3].video_object_layer.video_layer.rectangular_layer.video_object_layer_width",
        200,
        13,
        160,
    );
    field(
        &tree,
        "unit[3].video_object_layer.video_layer.rectangular_layer.video_object_layer_height",
        214,
        13,
        96,
    );
    assert_eq!(
        &raw[tree
            .find_by_path("unit[4].user_data")
            .unwrap()
            .span
            .byte_range()],
        b"test"
    );

    let samples = [GOV, I, P, B].concat();
    let (pictures, tree) = check(&samples, ctx);
    assert_eq!(pictures.context(), ctx);
    assert_eq!(tree.coverage().opaque_ranges, 3);
    let Header::Group(Section::Parsed(g)) = &pictures.units()[0].header else {
        panic!()
    };
    assert_eq!(
        (g.time_code_hours, g.time_code_minutes, g.time_code_seconds),
        (0, 0, 0)
    );
    for (index, mode, tick, bits) in [
        (1, CodingType::Intra, 0, 18),
        (2, CodingType::Predictive, 3, 22),
        (3, CodingType::Bidirectional, 1, 24),
    ] {
        let v = plane(&pictures, index).available().unwrap();
        assert_eq!(
            (v.vop_coding_type, v.modulo_time_base, v.vop_time_increment),
            (mode, 0, tick)
        );
        let c = v.coded.as_ref().unwrap();
        assert_eq!(c.vop_quant.get(), 5);
        assert_eq!(c.vop_rounding_type.is_some(), index == 2);
        assert_eq!(c.vop_fcode_forward.is_some(), index > 1);
        assert_eq!(c.vop_fcode_backward.is_some(), index == 3);
        let unit = &pictures.units()[index];
        let start = (unit.range.start + 4) * 8;
        assert_eq!(c.macroblocks, start + bits..unit.range.end * 8);
        let path = format!("unit[{index}].video_object_plane");
        field(&tree, &format!("{path}.modulo_time_base"), start + 2, 1, 0);
        field(
            &tree,
            &format!("{path}.vop_time_increment"),
            start + 4,
            4,
            tick.into(),
        );
        let n = tree
            .find_by_path(&format!("{path}.coded.macroblocks"))
            .unwrap();
        assert!(n.is_opaque());
        assert_eq!(
            tree.node_at_bit(BitPos::from_total_bits(0, c.macroblocks.start)),
            BitHit::Node(n.id)
        );
    }
    for (data, ctx, expected) in [
        (&raw, Context::default(), description),
        (&samples, ctx, pictures),
    ] {
        for split in 1..data.len() {
            assert_eq!(
                Headers::decode_with_exact(split_at(data, split), ctx).unwrap(),
                expected
            );
        }
    }
    let all = [raw, samples].concat();
    let (both, _) = check(&all, Context::default());
    assert_eq!(both.context(), ctx);
    assert_eq!(plane(&both, 8).available().unwrap().vop_time_increment, 1);
}

fn syntax(code: u8, pairs: &[(u32, u64)]) -> Vec<u8> {
    let mut bits = MsbBitWriter::new();
    for &(count, value) in pairs {
        bits.write_bits(count, value).unwrap();
    }
    bits.write_bit(false);
    while !bits.is_byte_aligned() {
        bits.write_bit(true);
    }
    let mut raw = vec![0, 0, 1, code];
    raw.extend(bits.into_vec());
    raw
}

fn simple_clock(rate: u16) -> Vec<u8> {
    rectangular_vol(rate, 96, 64, false, false)
}

fn rectangular_vol(rate: u16, width: u16, height: u16, interlaced: bool, resync: bool) -> Vec<u8> {
    syntax(
        0x20,
        &[
            (1, 0),
            (8, 1),
            (1, 0),
            (4, 1),
            (1, 0),
            (2, 0),
            (1, 1),
            (16, u64::from(rate)),
            (1, 1),
            (1, 0),
            (1, 1),
            (13, width.into()),
            (1, 1),
            (13, height.into()),
            (1, 1),
            (1, interlaced.into()),
            (1, 1),
            (1, 0),
            (1, 0),
            (1, 0),
            (1, 1),
            (1, (!resync).into()),
            (1, 0),
            (1, 0),
        ],
    )
}

#[test]
fn layer_updates_and_reset_boundaries_never_guess_a_plane_layout() {
    let empty = Context::default();
    let ctx = check(VOL, empty).0.context();
    let (no_layer, tree) = check(P, empty);
    let Section::Deferred(d) = plane(&no_layer, 0) else {
        panic!()
    };
    assert_eq!(
        (d.reason, d.unparsed_bits.clone()),
        (DeferredReason::MissingLayer, 32..64)
    );
    assert!(
        tree.find_by_path("unit[0].video_object_plane.unparsed_bits")
            .unwrap()
            .is_opaque()
    );
    for reset in [SEQUENCE, VISUAL, OBJECT, END, &[0, 0, 1, 0xb4]] {
        let (headers, tree) = check(&[reset, I].concat(), ctx);
        assert_eq!(
            headers.context().resolution(),
            Err(DeferredReason::MissingLayer)
        );
        assert!(matches!(plane(&headers, 1), Section::Deferred(_)));
        assert_eq!(tree.coverage().opaque_ranges, 1);
    }
    let mut source = [GOV, USER, B].concat();
    assert_eq!(check(&source, ctx).0.context(), ctx);
    source.extend(simple_clock(8));
    let repeat = syntax(0xb6, &[(2, 1), (3, 6), (1, 1), (3, 7), (1, 1), (1, 0)]);
    source.extend_from_slice(&repeat);
    let (updated, tree) = check(&source, ctx);
    assert_eq!(updated.context().resolution().unwrap().increment_bits(), 3);
    let v = plane(&updated, 4).available().unwrap();
    assert_eq!((v.modulo_time_base, v.vop_time_increment), (2, 7));
    assert!(v.coded.is_none());
    assert_eq!(tree.coverage().opaque_ranges, 2); // Earlier user data and B texture.
    assert_eq!(ctx.resolution().unwrap().ticks_per_second(), 12);
    let original = ctx;
    rejected(&[&simple_clock(8)[..], &VOL[..8]].concat(), ctx);
    assert_eq!(
        plane(&check(B, original).0, 0)
            .available()
            .unwrap()
            .vop_time_increment,
        1
    );
    let (back, tree) = check(&[VOL, I].concat(), updated.context());
    assert_eq!(back.context(), ctx);
    assert_eq!(tree.coverage().opaque_ranges, 1);
}

#[test]
fn modulo_time_base_has_one_integer_field_including_the_zero_terminator() {
    let ctx = check(&simple_clock(8), Context::default()).0.context();
    let path = "unit[0].video_object_plane.modulo_time_base";
    for n in [0u16, 2, 19, u16::MAX] {
        let mut vop = vec![(2, 0)];
        vop.extend(std::iter::repeat_n((1, 1), usize::from(n)));
        vop.extend([(1, 0), (1, 1), (3, 7), (1, 1), (1, 0)]);
        let raw = syntax(0xb6, &vop);
        let (headers, t) = check(&raw, ctx);
        assert_eq!(plane(&headers, 0).available().unwrap().modulo_time_base, n);
        field(&t, path, 34, u64::from(n) + 1, n.into());
        let word = t.find_by_path(path).unwrap();
        assert_eq!(
            t.node_at_bit(BitPos::from_total_bits(0, 34 + usize::from(n))),
            BitHit::Node(word.id)
        );
        assert_eq!(
            t.nodes
                .iter()
                .filter(|node| node.name() == "modulo_time_base")
                .count(),
            1
        );
        field(
            &t,
            "unit[0].video_object_plane.vop_time_increment",
            36 + usize::from(n),
            3,
            7,
        );
        let mut split = ByteReader::new(split_at(&raw, 5));
        assert_eq!(Headers::decode_with(&mut split, ctx).unwrap(), headers);
        assert_eq!(split.remaining(), 0);
    }
}

#[test]
fn unterminated_and_overlong_modulo_time_base_stop_at_the_first_decisive_bit() {
    let ctx = check(&simple_clock(8), Context::default()).0.context();
    let mut raw = vec![0, 0, 1, 0xb6, 0x3f];
    for (extra, status, width) in [
        (0, NodeStatus::Truncated, 6),
        (8192, NodeStatus::Invalid, u64::from(u16::MAX) + 1),
    ] {
        raw.extend(std::iter::repeat_n(0xff, extra));
        let t = rejected(&raw, ctx);
        let node = t
            .find_by_path("unit[0].video_object_plane.modulo_time_base")
            .unwrap();
        assert_eq!(node.status, status);
        assert_eq!(node.span.start, BitPos::new(4, 2));
        assert_eq!(node.span.wire_bits(), width);
        assert!(t.diagnostics.iter().any(|d| d.span == node.span));
        if status == NodeStatus::Invalid {
            let e = Headers::decode_with_exact(raw.as_slice(), ctx).unwrap_err();
            assert_eq!(e.diagnostic().unwrap().code(), "mpeg_video.limit");
        }
    }
}

#[test]
fn clock_width_uses_the_largest_valid_tick_even_at_powers_of_two() {
    for (rate, width) in [
        (1, 1),
        (2, 1),
        (3, 2),
        (4, 2),
        (8, 3),
        (9, 4),
        (1024, 10),
        (30000, 15),
        (65535, 16),
    ] {
        let (headers, t) = check(&simple_clock(rate), Context::default());
        assert!(!t.is_partial());
        let ctx = headers.context();
        let clock = ctx.resolution().unwrap();
        assert_eq!(
            (clock.ticks_per_second(), clock.increment_bits()),
            (rate, width)
        );
        let skip = |tick| {
            syntax(
                0xb6,
                &[(2, 1), (1, 0), (1, 1), (width, tick), (1, 1), (1, 0)],
            )
        };
        let (sample, tree) = check(&skip(u64::from(rate - 1)), ctx);
        let v = plane(&sample, 0).available().unwrap();
        assert_eq!(v.vop_time_increment, rate - 1);
        assert!(v.coded.is_none());
        assert!(!tree.is_partial());
        if u32::from(rate) < 1 << width {
            let t = rejected(&skip(rate.into()), ctx);
            let field = t
                .find_by_path("unit[0].video_object_plane.vop_time_increment")
                .unwrap();
            assert_eq!(field.status, NodeStatus::Invalid);
            assert_eq!(field.span, t.diagnostics[0].span);
        }
    }
    rejected(&simple_clock(0), Context::default());
}

#[test]
fn unsupported_tools_preserve_suffixes_and_retire_the_old_layer() {
    let ctx = check(VOL, Context::default()).0.context();
    let mut shape = VOL.to_vec();
    shape[7] |= 0x10; // binary shape, followed by valid timing
    let mut sprite = VOL.to_vec();
    sprite[13] |= 2;
    let mut complexity = VOL.to_vec();
    complexity[14] &= !0x10;
    let mut scalable = VOL.to_vec();
    scalable[15] |= 0x80;
    for (config, why) in [
        (&shape, DeferredReason::NonRectangular),
        (&sprite, DeferredReason::Sprite),
        (&complexity, DeferredReason::ComplexityEstimation),
        (&scalable, DeferredReason::Scalability),
    ] {
        let (packet, tree) = check(&[&config[..], P].concat(), ctx);
        assert_eq!(packet.context().resolution(), Err(why));
        assert_eq!(plane(&packet, 1).available(), Err(why));
        assert_eq!(tree.coverage().opaque_ranges, 2);
        let range = tree.nodes.iter().find(|n| n.is_opaque()).unwrap().span;
        assert_eq!(range.end, BitPos::from_byte(config.len()));
    }
    let studio = [&[0, 0, 1, 0xb0, 0xe1][..], VISUAL, OBJECT, VOL, GOV, P].concat();
    let (packet, tree) = check(&studio, ctx);
    assert_eq!(
        packet.context().profile(),
        Some(ProfileLevel::SimpleStudioL1)
    );
    assert_eq!(plane(&packet, 5).available(), Err(DeferredReason::Studio));
    assert_eq!(tree.coverage().opaque_ranges, 4);
    let recovered = check(&[SEQUENCE, VOL, I].concat(), packet.context()).0;
    assert!(plane(&recovered, 2).available().is_ok());
}

#[test]
fn each_known_header_is_bounded_at_the_next_prefix() {
    let empty = Context::default();
    let ctx = check(VOL, empty).0.context();
    for (data, min, config) in [
        (SEQUENCE, 5, empty),
        (VISUAL, 6, empty),
        (OBJECT, 4, empty),
        (VOL, 16, empty),
        (GOV, 7, ctx),
        (I, 7, ctx),
        (P, 7, ctx),
        (B, 8, ctx),
    ] {
        for end in 0..min {
            rejected(&data[..end], config);
            if end >= 4 {
                let tree = rejected(&[&data[..end], END].concat(), config);
                assert!(
                    tree.diagnostics
                        .iter()
                        .all(|d| d.span.end <= BitPos::from_byte(end))
                );
                assert!(tree.find_by_path("unit[1]").is_none());
            }
        }
    }
    let mut invalid = VOL.to_vec();
    invalid[7] &= !8;
    let t = rejected(&invalid, empty);
    let m = t
        .find_by_path("unit[0].video_object_layer.video_layer.timing.marker_bit")
        .unwrap();
    assert_eq!(m.status, NodeStatus::Invalid);
    assert_eq!(m.span.start, BitPos::new(7, 4));
    assert_eq!(t.diagnostics[0].span, m.span);
    for bad in [
        &[0, 0, 1, 0xc6][..],
        &[0, 0, 1, 0xff],
        &[0, 0, 1, 0xb1, 1],
        &[0, 0, 1, 0xb0, 1, 0],
        &[0, 0, 1, 0xb3, 0xc0, 0x10, 7],
        &[0, 0, 1, 0xb3, 0, 0x10, 0],
    ] {
        rejected(bad, empty);
    }
    let mut short = I.to_vec();
    short[4] |= 0xc0;
    rejected(&short, ctx);
    let mut bad_q = I.to_vec();
    bad_q[5] &= 0xf8;
    bad_q[6] &= 0x3f;
    rejected(&bad_q, ctx);
    let mut forward = P.to_vec();
    forward[6] &= !0x1c;
    rejected(&forward, ctx);
    let mut backward = B.to_vec();
    backward[6] &= !7;
    rejected(&backward, ctx);
}

#[test]
fn explicit_buffers_aspect_quantisation_and_new_prediction_keep_all_fields() {
    let build = |first, non_intra| {
        syntax(
            0x2b,
            &[
                (1, 1),
                (8, 17),
                (1, 1),
                (4, 5),
                (3, 2),
                (4, 15),
                (8, 13),
                (8, 17),
                (1, 1),
                (2, 1),
                (1, 0),
                (1, 1),
                (15, 1),
                (1, 1),
                (15, 4),
                (1, 1),
                (15, 3),
                (1, 1),
                (3, 5),
                (11, 1),
                (1, 1),
                (15, 7),
                (1, 1),
                (2, 0),
                (1, 1),
                (16, 12),
                (1, 1),
                (1, 1),
                (4, 3),
                (1, 1),
                (13, 192),
                (1, 1),
                (13, 144),
                (1, 1),
                (1, 1),
                (1, 1),
                (2, 0),
                (1, 1),
                (4, 7),
                (4, 10),
                (1, 1),
                (1, 1),
                (8, first),
                (8, 17),
                (8, 0),
                (1, 1),
                (8, non_intra),
                (8, 0),
                (1, 1),
                (1, 1),
                (1, 0),
                (1, 1),
                (1, 1),
                (1, 1),
                (2, 1),
                (1, 1),
                (1, 1),
                (1, 0),
            ],
        )
    };
    let (cfg, tree) = check(&build(8, 7), Context::default());
    assert!(!tree.is_partial());
    let StartCode::Layer(id) = cfg.units()[0].start_code else {
        panic!()
    };
    assert_eq!(id.index(), 11);
    let layer = layer(&cfg, 0).body.available().unwrap();
    let par = layer.extended_par.unwrap();
    assert_eq!((par.par_width.get(), par.par_height.get()), (13, 17));
    let vbv = layer.control.unwrap().vbv.unwrap();
    assert_eq!(
        (
            vbv.bit_rate_code(),
            vbv.buffer_size_code(),
            vbv.occupancy_code()
        ),
        (32772, 29, 32775)
    );
    assert_eq!(layer.timing.fixed_vop_time_increment, Some(3));
    let rect = layer.rectangle.available().unwrap();
    assert!(rect.interlaced);
    let tools = rect.tools.available().unwrap();
    assert_eq!(tools.precision.unwrap().bits_per_pixel.get(), 10);
    assert_eq!(tools.quarter_sample, Some(true));
    let mat = tools.matrices.as_ref().unwrap();
    let intra = mat.intra_quant_mat.as_ref().unwrap();
    assert_eq!(intra.transmitted(), [8, 17, 0]);
    assert_eq!(intra.in_scan_order()[1..], [17; 63]);
    assert_eq!(
        mat.nonintra_quant_mat.as_ref().unwrap().in_scan_order(),
        [7; 64]
    );
    let path = "unit[0].video_object_layer.video_layer.rectangular_layer.coding_tools.matrices.intra_quant_mat";
    assert_eq!(tree.find_by_path(path).unwrap().span.effective_bits, 24);
    assert!(tree.find_by_path(&format!("{path}.entry[3]")).is_none());
    let res = tools.resilience.available().unwrap();
    assert_eq!(res.reversible_vlc, Some(true));
    assert!(res.new_prediction.is_some());
    for (bad_first, bad_inter) in [(0, 7), (9, 7), (8, 0)] {
        rejected(&build(bad_first, bad_inter), Context::default());
    }

    let sample = syntax(
        0xb6,
        &[
            (2, 1),
            (1, 0),
            (1, 1),
            (4, 1),
            (1, 1),
            (1, 1),
            (7, 70),
            (1, 1),
            (7, 69),
            (1, 1),
            (1, 1),
            (1, 0),
            (3, 2),
            (1, 1),
            (1, 0),
            (7, 98),
            (3, 3),
            (8, 0xed),
        ],
    );
    let (decoded, tree) = check(&sample, cfg.context());
    let c = plane(&decoded, 0)
        .available()
        .unwrap()
        .coded
        .as_ref()
        .unwrap();
    let pred = c.prediction.unwrap();
    assert_eq!((pred.vop_id, pred.vop_id_for_prediction), (70, Some(69)));
    assert!(c.interlace.unwrap().top_field_first);
    assert_eq!(c.vop_reduced_resolution, Some(false));
    assert_eq!(c.vop_quant.get(), 98);
    assert_eq!(c.vop_fcode_forward.unwrap().get(), 3);
    field(
        &tree,
        "unit[0].video_object_plane.coded.vop_quant",
        65,
        7,
        98,
    );
}

#[test]
fn code_tables_preserve_unassigned_values_and_visual_colour_differs_from_h262() {
    for raw in 0..=u8::MAX {
        if raw <= 0xc5 {
            assert_eq!(u8::from(StartCode::try_from(raw).unwrap()), raw)
        } else {
            assert!(StartCode::try_from(raw).is_err())
        }
        assert_eq!(u8::from(ProfileLevel::try_from(raw).unwrap()), raw);
        assert_eq!(u8::from(LayerType::try_from(raw).unwrap()), raw);
    }
    let StartCode::VideoObject(id) = StartCode::try_from(31).unwrap() else {
        panic!()
    };
    assert_eq!(id.index(), 31);
    let raw = [&[0, 0, 1, 0xb0, 0x17][..], &[0, 0, 1, 0x30, 77]].concat();
    let (packet, t) = check(&raw, Context::default());
    assert!(matches!(
        packet.context().profile(),
        Some(ProfileLevel::Reserved(_))
    ));
    assert_eq!(packet.units()[1].header, Header::Other(9..10));
    assert_eq!(t.coverage().opaque_ranges, 1);
    let description = |p, t, m| {
        syntax(
            0xb5,
            &[
                (1, 0),
                (4, 1),
                (1, 1),
                (3, 5),
                (1, 1),
                (1, 1),
                (8, p),
                (8, t),
                (8, m),
            ],
        )
    };
    let (decoded, t) = check(&description(8, 12, 8), Context::default());
    let Header::VisualObject(Section::Parsed(object)) = &decoded.units()[0].header else {
        panic!()
    };
    let signal = object.signal.unwrap();
    let c = signal.colour.unwrap();
    assert!(signal.video_range);
    assert_eq!(c.colour_primaries, ColourPrimaries::GenericFilm);
    assert_eq!(c.transfer_characteristics, TransferCharacteristics::Bt1361);
    assert_eq!(c.matrix_coefficients, MatrixCoefficients::YCgCo);
    field(
        &t,
        "unit[0].visual_object.signal.colour.colour_primaries",
        43,
        8,
        8,
    );
    let (reserved, _) = check(&description(3, 3, 3), Context::default());
    let Header::VisualObject(Section::Parsed(obj)) = &reserved.units()[0].header else {
        panic!()
    };
    let c = obj.signal.unwrap().colour.unwrap();
    assert!(matches!(c.colour_primaries, ColourPrimaries::Reserved(_)));
    assert!(matches!(
        c.transfer_characteristics,
        TransferCharacteristics::Reserved(_)
    ));
    assert!(matches!(
        c.matrix_coefficients,
        MatrixCoefficients::Reserved(_)
    ));
    for d in [
        description(0, 1, 1),
        description(1, 0, 1),
        description(1, 1, 0),
    ] {
        rejected(&d, Context::default());
    }
}

#[test]
fn an_exhausted_tree_does_not_change_layer_activation_or_skip_validation() {
    let mut bytes = USER.repeat(32768);
    bytes.extend_from_slice(VOL);
    bytes.extend_from_slice(P);
    let ctx = Context::default();
    let report = Headers::inspect_slice_with(&bytes, ctx);
    assert!(report.tree.output_budget_exhausted);
    let parsed = report.parsed.unwrap();
    assert_eq!(parsed, Headers::decode_with_exact(&bytes[..], ctx).unwrap());
    assert_eq!(
        parsed.context().resolution().unwrap().ticks_per_second(),
        12
    );
    drop(parsed);
    drop(report.tree);
    bytes.extend_from_slice(&[0, 0, 1, 0xb6, 0x1f, 0x9f]);
    let result = Headers::inspect_slice_with(&bytes, ctx);
    assert!(result.tree.output_budget_exhausted);
    assert_eq!(
        result.parsed.unwrap_err().diagnostic().unwrap().code(),
        "mpeg_video.invalid"
    );
    assert!(Headers::decode_with_exact(&bytes[..], ctx).is_err());
}

#[test]
fn absent_layer_identifier_inherits_the_visual_object_across_packets() {
    let empty = Context::default();
    let ctx = check(&[VISUAL, OBJECT].concat(), empty).0.context();
    let (cfg, tree) = check(INHERITED, ctx);
    assert_eq!(cfg.context().resolution().unwrap().ticks_per_second(), 12);
    assert!(!tree.is_partial());
    let v = layer(&cfg, 0).body.available().unwrap();
    assert_eq!(
        v.rectangle
            .available()
            .unwrap()
            .tools
            .available()
            .unwrap()
            .quarter_sample,
        Some(false)
    );
    assert!(plane(&check(P, cfg.context()).0, 0).available().is_ok());
    let reserved = check(b"\0\0\x01\xb5\xb1\x13", ctx).0.context();
    let inherited = check(INHERITED, reserved).0;
    assert_eq!(
        inherited.context().resolution(),
        Err(DeferredReason::UnknownLayer)
    );
    let overridden = check(VOL, reserved).0.context();
    assert_eq!(overridden.resolution().unwrap().ticks_per_second(), 12);
    assert_eq!(
        check(INHERITED, overridden).0.context().resolution(),
        Err(DeferredReason::UnknownLayer)
    );
    // A sequence boundary restores version 1, even if the next layer
    // starts without an explicit Visual Object.
    for reset in [SEQUENCE, END, &[0, 0, 1, 0xb4], &[0, 0, 1, 0xb5, 9]] {
        let ctx = check(reset, ctx).0.context();
        assert_eq!(ctx, check(reset, empty).0.context());
    }
}

#[test]
fn unsupported_versions_do_not_activate_a_layout_or_poison_its_replacement() {
    let active = check(VOL, Context::default()).0.context();
    for (byte, reason) in [
        (0xd0, DeferredReason::Studio),
        (0xd8, DeferredReason::UnknownLayer),
    ] {
        let mut raw = VOL.to_vec();
        raw[5] = byte;
        let (cfg, tree) = check(&raw, active);
        assert_eq!(cfg.context().resolution(), Err(reason));
        assert_eq!(tree.coverage().opaque_ranges, 1);
        assert_eq!(
            plane(&check(I, cfg.context()).0, 0).available(),
            Err(reason)
        );
        assert_eq!(check(VOL, cfg.context()).0.context(), active);
    }
    for raw in [
        b"\0\0\x01\x20\x07\x80\x00".as_slice(),
        b"\0\0\x01\xb5\xa1\x13",
    ] {
        let cfg = check(raw, active).0;
        let (group, tree) = check(b"\0\0\x01\xb3\0\x08\0\x0f", cfg.context());
        let Header::Group(Section::Deferred(d)) = &group.units()[0].header else {
            panic!()
        };
        assert_eq!(d.reason, DeferredReason::Studio);
        assert_eq!(d.unparsed_bits, 32..64);
        assert_eq!(tree.coverage().opaque_ranges, 1);
    }
}

#[test]
fn reserved_priorities_and_zero_fixed_increment_retain_their_wire_values() {
    let empty = Context::default();
    for (data, path, start) in [
        (
            b"\0\0\x01\xb5\xa8\x13".as_slice(),
            "unit[0].visual_object.identifier.visual_object_priority",
            37,
        ),
        (
            b"\0\0\x01\x20\x08\xd4\x0d\x08\0\x65\x05\x04\x0c\x14\x18\x3f",
            "unit[0].video_object_layer.identifier.video_object_layer_priority",
            46,
        ),
    ] {
        let (packet, tree) = check(data, empty);
        field(&tree, path, start, 3, 0);
        let value = match &packet.units()[0].header {
            Header::VisualObject(Section::Parsed(v)) => {
                v.identifier.unwrap().visual_object_priority
            }
            Header::Layer(l) => l.identifier.unwrap().video_object_layer_priority,
            _ => panic!(),
        };
        assert!(matches!(
            value,
            codec_mpeg_video::visual::codes::Priority::Reserved(_)
        ));
        assert_eq!(u8::from(value), 0);
    }
    let (cfg, _) = check(b"\0\0\x01\x20\0\x84\x40\x03\x30\x83\x02\x08\x0a\x31", empty);
    let timing = layer(&cfg, 0).body.available().unwrap().timing;
    assert_eq!(timing.fixed_vop_time_increment, Some(0));
}
