use super::{
    Context, bidirectional, check, cover, layer,
    pictures::{self, DC, FLAT, INTRA, layout},
    predictive, rectangular_vol, syntax,
};
use bytes::Bytes;
use codec_mpeg_video::{
    VideoError,
    visual::picture::{Combined, FutureReference, Picture, PictureContext, inspect},
};
use wire_codec::{
    BitHit, BitPos, NodeStatus, SyntaxTree, SyntaxValue, WireDecodeWith, WireInspectWith,
};
use yams_diagnostics::Diagnostic;

fn leaf(tree: &SyntaxTree, pos: BitPos) -> &wire_codec::SyntaxNode {
    let BitHit::Node(id) = tree.node_at_bit(pos) else {
        panic!("no field at {pos:?}")
    };
    tree.get(id).unwrap()
}

fn compare(raw: &[u8], ctx: PictureContext<'_>) {
    let bytes = Bytes::copy_from_slice(raw);
    let full = match ctx {
        PictureContext::Layer(layer) => Picture::inspect_bytes_with(bytes.clone(), layer),
        PictureContext::Future(future) => Picture::inspect_bytes_with(bytes.clone(), future),
    };
    let picture = full.parsed.unwrap();
    let original = &full.tree;
    for byte in 0..raw.len() {
        let r = inspect(bytes.clone(), ctx, Some(byte), &mut || false);
        assert_eq!(&r.parsed.unwrap(), picture.header());
        assert!(!r.tree.output_budget_exhausted);
        cover(&r.tree, raw.len());
        for bit in 0..8 {
            let pos = BitPos::from_total_bits(0, byte * 8 + bit);
            let a = leaf(original, pos);
            let b = leaf(&r.tree, pos);
            assert_eq!(original.node_path(a.id), r.tree.node_path(b.id), "{pos:?}");
            assert_eq!((&a.value, a.span, a.status), (&b.value, b.span, b.status));
        }
    }
}

#[test]
fn each_byte_retains_the_same_fields_across_quant_switches_resync_and_skips() {
    compare(FLAT, PictureContext::Layer(layout(25, 16, false, false)));
    let mut bits = pictures::prefix(1, 12);
    // DC uses the previous quantiser. The next MB must resume at 13.
    bits.extend([(4, 1), (1, 0), (4, 3), (2, 2), DC, (9, 1), INTRA]);
    let ctx = layout(8, 32, false, false);
    compare(&syntax(0xb6, &bits), PictureContext::Layer(ctx));
    compare(predictive::THIRD, PictureContext::Layer(ctx));
    for extension in [false, true] {
        compare(
            &pictures::resynchronised(extension),
            PictureContext::Layer(layout(8, 32, false, true)),
        );
    }
    let future = FutureReference::scan(
        Bytes::from_static(b"\0\0\x01\xb6\x57\xc0\xcb\x82\x0d"),
        ctx,
        &mut || false,
    )
    .unwrap();
    compare(
        b"\0\0\x01\xb6\x93\x81\x93\x7f",
        PictureContext::Future(&future),
    );
}

#[test]
fn folded_packets_never_hide_the_first_error_or_consume_a_suffix() {
    let ctx = layout(8, 32, false, true);
    let mut invalid = pictures::resynchronised(true);
    invalid[11] &= 0xc1; // zero quant_scale in the second packet
    let raw = pictures::resynchronised(true);
    for sample in (0..raw.len())
        .map(|i| &raw[..i])
        .chain([invalid.as_slice(), &[&raw[..], super::END].concat()])
    {
        let plain = Picture::decode_with_exact(sample, ctx)
            .unwrap_err()
            .diagnostic()
            .unwrap();
        let traced = Picture::inspect_slice_with(sample, ctx);
        let page = inspect(
            Bytes::copy_from_slice(sample),
            PictureContext::Layer(ctx),
            None,
            &mut || false,
        );
        let error = page.parsed.unwrap_err().diagnostic().unwrap();
        assert_eq!(plain.code(), error.code());
        assert_eq!(plain.fields(), error.fields());
        assert_eq!(
            page.tree.root().unwrap().span,
            traced.tree.root().unwrap().span
        );
        assert_eq!(
            page.tree.diagnostics.first().map(|d| d.span),
            traced.tree.diagnostics.first().map(|d| d.span)
        );
    }
    let page = inspect(
        invalid.into(),
        PictureContext::Layer(ctx),
        Some(0),
        &mut || false,
    );
    let node = page
        .tree
        .find_by_path("video_object_plane.coded.video_packet[1].header.quant_scale")
        .unwrap();
    assert_eq!(node.status, NodeStatus::Invalid);
    assert_eq!(node.span, page.tree.diagnostics[0].span);
}

#[test]
fn a_byte_near_the_end_of_a_large_picture_costs_only_its_own_macroblocks() {
    let vol = rectangular_vol(8, 4096, 4096, false, true);
    let cfg = check(&vol, Context::default()).0;
    let ctx = Combined::try_from(layer(&cfg, 0)).unwrap();
    let count = usize::from(ctx.columns()) * usize::from(ctx.rows());
    let mut bits = predictive::prefix(1, false);
    bits.extend(std::iter::repeat_n((1, 1), count));
    let p = Bytes::from(syntax(0xb6, &bits));
    let byte = p.len() - 2;
    let page = inspect(
        p.clone(),
        PictureContext::Layer(ctx),
        Some(byte),
        &mut || false,
    );
    let first = page.parsed.unwrap().coded.unwrap().macroblocks.start;
    let tree = page.tree;
    cover(&tree, p.len());
    assert!(tree.nodes.len() < 150 && !tree.output_budget_exhausted);
    for offset in byte * 8..byte * 8 + 8 {
        let node = leaf(&tree, BitPos::from_total_bits(0, offset));
        assert_eq!(node.value, SyntaxValue::Bool(true));
        assert_eq!(
            tree.node_path(node.id),
            format!(
                "video_object_plane.coded.video_packet[0].macroblock[{}].not_coded",
                offset - first
            )
        );
    }
    let r = FutureReference::scan(p.clone(), ctx, &mut || false).unwrap();
    let mut b = syntax(0xb6, &bidirectional::prefix(1, 1, false, 3));
    let page = inspect(
        Bytes::copy_from_slice(&b),
        PictureContext::Future(&r),
        None,
        &mut || false,
    );
    page.parsed.unwrap();
    cover(&page.tree, b.len());
    assert!(page.tree.nodes.len() < 60 && !page.tree.output_budget_exhausted);
    let skipped = page
        .tree
        .find_by_path("video_object_plane.coded.video_packet[0].macroblock[0].co_located_not_coded")
        .unwrap();
    assert_eq!(skipped.value, SyntaxValue::Bool(true));
    assert!(page.tree.nodes.iter().any(|n| matches!(
        n.value,
        SyntaxValue::OmittedRange {
            start_index: 1,
            end_index: 65536,
            total: 65536
        }
    ) && n.span.wire_bits() == 0));
    *b.last_mut().unwrap() |= 1;
    let page = inspect(b.into(), PictureContext::Future(&r), None, &mut || false);
    assert!(page.parsed.is_err());
    assert_eq!(
        page.tree
            .find_by_path("video_object_plane.coded.video_packet[0].zero_bit")
            .unwrap()
            .status,
        NodeStatus::Invalid
    );
}

#[test]
fn cancellation_and_bad_references_cannot_produce_a_page() {
    let ctx = layout(8, 32, false, false);
    let raw = Bytes::from_static(predictive::THIRD);
    for at in 1..=4 {
        let mut n = 0;
        let mut stop = || {
            n += 1;
            n == at
        };
        assert!(matches!(
            FutureReference::scan(raw.clone(), ctx, &mut stop),
            Err(VideoError::Cancelled)
        ));
    }
    for at in 1..=6 {
        let mut n = 0;
        let mut stop = || {
            n += 1;
            n == at
        };
        let page = inspect(raw.clone(), PictureContext::Layer(ctx), None, &mut stop);
        assert!(matches!(page.parsed, Err(VideoError::Cancelled)));
    }
    let b = Bytes::from_static(b"\0\0\x01\xb6\x93\x81\x93\x7f");
    for bad in [
        b,
        raw.slice(..raw.len() - 1),
        Bytes::from([&raw[..], super::END].concat()),
    ] {
        assert!(FutureReference::scan(bad, ctx, &mut || false).is_err());
    }
    let page = inspect(
        raw.clone(),
        PictureContext::Layer(ctx),
        Some(raw.len()),
        &mut || false,
    );
    assert!(matches!(
        page.parsed,
        Err(VideoError::Invalid {
            field: "focus_byte",
            ..
        })
    ));
}
