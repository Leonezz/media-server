use bytes::Bytes;
use wire_codec::{
    BitHit, ByteCursor, ByteReader, InspectOptions, NodeStatus, StructSchema, SyntaxNode,
    SyntaxTree, SyntaxValue, WireCodecError, WireDecodeWith, WireInspectWith,
};

use crate::{
    errors::Av1CodecError,
    headers::{FrameHeader, FrameSyntax, HeaderContext, read_tile_group},
    obu::{Av1Obu, Av1ObuType},
    seq::Av1SequenceHeader,
};

use super::{FrameContext, History, Tile, TileError};

// Three 16x16 frames of five-color 4x4 checks shifted by one cell per
// frame. Independently encoded with aomenc (screen content, CQ 28, lag 0).
// Sequence and frame OBU payloads, without the IVF transport.
const SEQUENCE: &[u8] = &[0, 0, 0, 1, 0x9f, 0xf9, 0xb5, 0xf3, 0, 0x80];
const KEY: &[u8] = &[
    0x14, 0x00, 0x21, 0x60, 0x00, 0x00, 0x80, 0x00, 0x00, 0x80, 0x11, 0xa2, 0x09, 0x7d, 0xff, 0xff,
    0xd6, 0xda, 0x77, 0x77, 0xa1, 0xc5, 0xe0, 0x1a, 0xe7, 0x8b, 0xe6, 0x27, 0x07, 0x58, 0x32, 0x3a,
    0xec, 0x8e, 0xa7, 0xda,
];
const INTER: &[u8] = &[
    0x32, 0x01, 0xe0, 0x40, 0x00, 0x00, 0x23, 0x5c, 0x00, 0x00, 0x01, 0x20, 0x1d, 0x00, 0x40, 0,
    0xc1, 0xdb, 0xfd, 0x9e, 0x42, 0xff, 0x0f, 0xa4, 0x03, 0x8b, 0xaf, 0x4b, 0xd0, 0xd5, 0x3b, 0x8b,
    0x31, 0x46, 0x48, 0xf8, 0x01, 0xf1, 0x99, 0xee, 0x7e, 0x56, 0x29, 0xbe, 0x1b, 0x0f, 0x2b, 0xad,
    0x09, 0x51, 0x62, 0x6e, 0x8a,
];
const INHERITED: &[u8] = &[
    0x32, 0x02, 0x00, 0x82, 0x00, 0x00, 0x23, 0x5c, 0x00, 0x00, 0x01, 0x20, 0x00, 0x00, 0x40, 0,
    0xbd, 0x21, 0x1d, 0x77, 0xc6, 0xea, 0x95, 0xf1, 0x48, 0x4a, 0xba, 0x18, 0x64, 0x04, 0xd8, 0x34,
    0x58, 0x8f, 0x60, 0x80, 0x71, 0xc4, 0x75, 0xc0, 0xf3, 0xfc, 0xb8,
];

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error(transparent)]
    Wire(#[from] WireCodecError),
    #[error(transparent)]
    Header(#[from] Av1CodecError),
    #[error(transparent)]
    Tile(#[from] TileError),
}

type Slots = [Option<(FrameHeader, History)>; 8];

fn setup<'a>(bytes: &'a [u8], slots: &Slots) -> (FrameContext, &'a [u8]) {
    let seq = Av1SequenceHeader::parse_payload(SEQUENCE).unwrap();
    let ctx = HeaderContext {
        sequence: &seq,
        obu_type: Av1ObuType::Frame,
        extension: None,
        previous_frame_id: None,
        references: slots
            .each_ref()
            .map(|r| r.as_ref().map(|(header, _)| header)),
    };
    let (syntax, tile) = FrameSyntax::decode_with_prefix(bytes, ctx).unwrap();
    let FrameSyntax::Coded(h) = syntax else {
        panic!("coded fixture expected")
    };
    let histories = slots
        .each_ref()
        .map(|r| r.as_ref().map(|(_, history)| history));
    (FrameContext::new(&seq, &h, histories).unwrap(), tile)
}

// Isolate the coded tile in order to test even its shortest invalid prefixes
// independently of the outer OBU length and pixel reconstruction.
#[derive(Debug)]
struct Group(Vec<Tile>);

impl Group {
    fn only(mut self) -> Tile {
        assert_eq!(self.0.len(), 1);
        self.0.pop().unwrap()
    }
}

impl WireInspectWith<&mut FrameContext> for Group {
    type Error = Error;
    const SCHEMA: &'static StructSchema = &Av1Obu::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        frame: &mut FrameContext,
    ) -> Result<Self, Self::Error> {
        let mut out = Vec::new();
        read_tile_group(c, &frame.h.clone(), 0, true, |bounds, bytes, trace| {
            out.push(frame.read_tile(&bounds, 0, &bytes, trace, &mut || false)?);
            Ok::<_, Error>(())
        })?;
        Ok(Self(out))
    }
}

fn continuous(tree: &SyntaxTree) {
    assert!(tree.diagnostics.is_empty(), "{:?}", tree.diagnostics);
    for parent in &tree.nodes {
        let mut end = parent.span.start;
        let mut group = false;
        for child in tree.nodes.iter().filter(|n| n.parent == Some(parent.id)) {
            group = true;
            assert_eq!(child.span.start, end, "{}", child.name());
            assert!(child.span.end <= parent.span.end);
            end = child.span.end;
        }
        if group {
            assert_eq!(end, parent.span.end);
        } else if parent.span.wire_bits() > 0 {
            assert_eq!(tree.node_at_bit(parent.span.start), BitHit::Node(parent.id));
        }
    }
}

fn symbol<'a>(
    tree: &'a SyntaxTree,
    suffix: &str,
    value: SyntaxValue,
    bits: std::ops::Range<u64>,
) -> &'a SyntaxNode {
    let path = format!("tile[0].tile_data.symbols.{suffix}");
    let node = tree.find_by_path(&path).unwrap_or_else(|| panic!("{path}"));
    assert_eq!(node.value, value);
    assert_eq!(
        node.span.start.to_wire_bits()..node.span.end.to_wire_bits(),
        bits
    );
    node
}

fn check_palette(tile: &Tile, tree: &SyntaxTree, bytes: &[u8]) {
    use SyntaxValue::{Bool, UInt};

    assert_eq!(tile.blocks.len(), 1);
    let b = &tile.blocks[0];
    assert_eq!((b.width, b.height, b.qindex), (16, 16, 11));
    assert_eq!(b.path, [3, 3, 0, 255, 255, 255]);
    assert_eq!(b.palette, [5, 3]);
    let palette = b.palette_data.as_ref().unwrap();
    assert_eq!(&palette.colors[0][..5], &[24, 74, 124, 174, 224]);
    assert_eq!(&palette.colors[1][..3], &[74, 124, 174]);
    assert_eq!(&palette.colors[2][..3], &[124, 174, 224]);
    assert_eq!(
        &palette.indices[0][..16],
        &[0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3]
    );

    // The skipped residuals still supply prediction geometry and causal edges.
    assert_eq!(b.transforms, 0..6);
    assert!(tile.transforms.iter().all(|tx| tx.width == 8
        && tx.height == 8
        && tx.eob == 0
        && tx.kind.is_none()
        && tx.levels.is_empty()));
    let below = tile.transforms[2].edges;
    assert!(below.above && below.top_right && !below.left && !below.bottom_left);
    assert!(!tile.transforms[1].edges.bottom_left);
    assert!(tile.levels.is_empty());

    let partition = symbol(tree, "partition_node[2].partition", UInt(0), 0..2);
    assert_eq!(partition.value_info().unwrap().label, "PARTITION_NONE");
    assert!(!tree.find_by_path("tile[0].tile_data").unwrap().is_opaque());
    symbol(tree, "block[0].skip", Bool(false), 2..2);
    let mode = symbol(tree, "block[0].intra_frame_y_mode", UInt(0), 2..3);
    assert_eq!(mode.value_info().unwrap().label, "DC_PRED");
    assert!(mode.desc.semantics.values.unwrap().lookup(13).is_none());
    let chroma = tree
        .find_by_path("tile[0].tile_data.symbols.block[0].uv_mode")
        .unwrap();
    assert_eq!(
        chroma
            .desc
            .semantics
            .values
            .unwrap()
            .lookup(13)
            .unwrap()
            .label,
        "UV_CFL_PRED"
    );
    let n = symbol(tree, "block[0].palette_colors_y", UInt(24), 13..21);
    assert_eq!(&bytes[n.span.byte_range()], &[0xa2, 0x09]);
    symbol(tree, "block[0].palette_delta_y[1]", UInt(49), 29..35);
    symbol(tree, "trailing_one_bit", Bool(true), 206..207);
    symbol(tree, "padding_zero_bits", UInt(0), 207..208);
}

const MV_CLASS: &str = "block[2].motion_vector[0].mv_component[0].mv_class";

fn check_inter(tile: &Tile, tree: &SyntaxTree, bytes: &[u8], slots: &Slots) {
    use SyntaxValue::{Bool, UInt};

    assert_eq!(
        tile.blocks.iter().map(|b| b.mv[0]).collect::<Vec<_>>(),
        [[0, 0], [32, 0], [0, 32], [-64, -64]]
    );
    assert_eq!((tile.transforms.len(), tile.levels.len()), (12, 192));
    let tx = &tile.transforms[0];
    assert_eq!(
        (tx.eob, tx.kind, tile.levels[tx.levels.start]),
        (1, Some(0), 29)
    );
    let n = symbol(tree, MV_CLASS, UInt(1), 81..85);
    assert_eq!(n.value_info().unwrap().label, "MV_CLASS_1");
    let eob = symbol(tree, "block[2].transform[1].eob_pt_16", UInt(4), 97..99);
    assert_eq!(eob.value_info().unwrap().label, "EOB 9-16");
    assert!(eob.desc.semantics.values.unwrap().lookup(5).is_none());
    symbol(
        tree,
        "block[2].transform[1].eob_extra_bit[1]",
        Bool(true),
        101..102,
    );

    // A focused page must retain the address of the selected group even
    // when earlier siblings are folded and it spans more than the page size.
    let focus = tree.arithmetic_group(n.id).unwrap();
    let options = InspectOptions::new().with_arithmetic_page(focus, 8);
    let page = Group::inspect_bytes_with_options(
        Bytes::copy_from_slice(bytes),
        &mut setup(INTER, slots).0,
        options,
    );
    assert_eq!(&page.parsed.unwrap().only(), tile);
    assert_eq!(symbol(&page.tree, MV_CLASS, UInt(1), 81..85).span, n.span);
    let omitted = page.tree.omitted_ranges();
    assert!(omitted.iter().any(|o| o.name() == "earlier_symbols"));
    assert!(omitted.iter().any(|o| o.name() == "later_symbols"));
    continuous(&page.tree);
}

#[test]
fn palette_motion_and_inherited_frame_probabilities() {
    let mut slots: Slots = std::array::from_fn(|_| None);
    for (index, payload) in [KEY, INTER, INHERITED].into_iter().enumerate() {
        let (mut plain, bytes) = setup(payload, &slots);
        let (mut traced, _) = setup(payload, &slots);
        let mut cursor = ByteReader::new(bytes);
        let tile = Group::decode_wire_with(&mut cursor, &mut plain)
            .unwrap()
            .only();
        assert!(cursor.is_empty());
        let report = Group::inspect_slice_with(bytes, &mut traced);
        assert_eq!(report.parsed.unwrap().only(), tile);
        continuous(&report.tree);
        assert!(!report.tree.is_partial());
        match index {
            0 => check_palette(&tile, &report.tree, bytes),
            1 => check_inter(&tile, &report.tree, bytes, &slots),
            _ => {
                assert_eq!(traced.h.primary_ref_frame, 0);
                assert_eq!(traced.h.ref_frame_idx[0], 1);
                assert_eq!(
                    tile.blocks.iter().map(|b| b.mv[0]).collect::<Vec<_>>(),
                    [[0, 0], [64, 0], [0, 64], [0, 0]]
                );
                assert_eq!(tile.levels.len(), 256);
                symbol(&report.tree, MV_CLASS, SyntaxValue::UInt(2), 63..67);
            }
        }
        let header = traced.h.clone();
        let history = traced.finish();
        for (i, slot) in slots.iter_mut().enumerate() {
            if header.refresh_frame_flags & (1 << i) != 0 {
                *slot = Some((header.clone(), history.clone()));
            }
        }
    }
}

#[test]
fn truncated_tiles_preserve_the_prefix_and_cannot_advance_a_frame() {
    let slots: Slots = std::array::from_fn(|_| None);
    let (mut plain, bytes) = setup(KEY, &slots);
    let (mut traced, _) = setup(KEY, &slots);
    for len in 1..bytes.len() {
        let mut cursor = ByteReader::new(&bytes[..len]);
        let ordinary = Group::decode_wire_with(&mut cursor, &mut plain);
        let (report, rest) =
            Group::inspect_prefix_with(Bytes::copy_from_slice(&bytes[..len]), &mut traced);
        assert_eq!(cursor.remaining(), rest.len());
        let Error::Tile(actual) = ordinary.unwrap_err() else {
            panic!("prefix {len}")
        };
        let Error::Tile(observed) = report.parsed.unwrap_err() else {
            panic!("prefix {len}")
        };
        assert_eq!(actual, observed);
        assert_eq!(actual, TileError::Truncated { bit: len * 8 });
        let d = &report.tree.diagnostics[0];
        let node = report.tree.get(d.node_id).unwrap();
        assert_eq!(node.status, NodeStatus::Truncated);
        assert!(node.value_info().is_none());
        assert_eq!(d.span, node.span);
        assert_eq!(node.span.end.to_wire_bits(), len as u64 * 8);
        symbol(
            &report.tree,
            "partition_node[2].partition",
            SyntaxValue::UInt(0),
            0..2,
        );
    }

    // Neither failed attempt may commit probabilities or mark tile 0 finished.
    let tile = Group::decode_wire_with(&mut ByteReader::new(bytes), &mut plain)
        .unwrap()
        .only();
    let restored = Group::inspect_slice_with(bytes, &mut traced);
    assert_eq!(restored.parsed.unwrap().only(), tile);
    check_palette(&tile, &restored.tree, bytes);
    assert!(matches!(
        Group::decode_wire_with(&mut ByteReader::new(bytes), &mut plain),
        Err(Error::Tile(TileError::Invalid(_)))
    ));
}

#[test]
fn nonzero_padding_reports_the_offending_bit_and_cancellation_rolls_back() {
    let slots: Slots = std::array::from_fn(|_| None);
    let (mut frame, bytes) = setup(KEY, &slots);
    let bad = [bytes, &[0, 1]].concat();
    let report = Group::inspect_slice_with(&bad, &mut frame);
    assert!(matches!(
        report.parsed,
        Err(Error::Tile(TileError::Invalid(_)))
    ));
    let n = symbol(
        &report.tree,
        "padding_zero_bits",
        SyntaxValue::UInt(1),
        207..224,
    );
    assert_eq!(n.status, NodeStatus::Invalid);
    assert_eq!(report.tree.diagnostics[0].span, n.span);
    symbol(
        &report.tree,
        "trailing_one_bit",
        SyntaxValue::Bool(true),
        206..207,
    );

    let original = Group::inspect_slice_with(bytes, &mut setup(KEY, &slots).0)
        .parsed
        .unwrap()
        .only();
    let mut trace = wire_codec::ArithmeticTrace::default();
    let mut count = 0;
    let result = frame.read_tile(&original.bounds, 0, bytes, &mut trace, &mut || {
        count += 1;
        count == 2
    });
    assert_eq!(result, Err(TileError::Cancelled));
    assert_eq!(
        frame
            .read_tile(&original.bounds, 0, bytes, &mut trace, &mut || false)
            .unwrap(),
        original
    );
}

#[test]
fn dimensions_are_validated_before_allocating_tile_history() {
    let (frame, _) = setup(KEY, &std::array::from_fn(|_| None));
    let mut h = frame.h.clone();
    for (width, height) in [(0, 16), (16, 0), (65536, 65536), (65537, 1)] {
        h.width = width;
        h.height = height;
        h.mi_cols = width.div_ceil(8) * 2;
        h.mi_rows = height.div_ceil(8) * 2;
        assert!(matches!(
            FrameContext::new(&frame.seq, &h, [None; 8]),
            Err(TileError::Limit)
        ));
    }
}

#[test]
fn adjacent_tiles_have_independent_entropy_and_prediction_boundaries() {
    // Neutral 128x64 YUV, encoded with aomenc --sb-size=64 --tile-columns=1,
    // once with a combined Frame OBU and once with two Tile Group OBUs.
    let sequence =
        Av1SequenceHeader::parse_payload(&[0, 0, 0, 3, 0x2f, 0xff, 0xcd, 0xaf, 0x98, 4]).unwrap();
    let make_frame = |obu_type, bytes: &[u8]| {
        let context = HeaderContext {
            sequence: &sequence,
            obu_type,
            extension: None,
            previous_frame_id: None,
            references: [None; 8],
        };
        let (FrameSyntax::Coded(h), rest) =
            FrameSyntax::decode_with_prefix(bytes, context).unwrap()
        else {
            panic!("expected keyframe")
        };
        assert!(rest.is_empty());
        FrameContext::new(&sequence, &h, [None; 8]).unwrap()
    };
    let mut combined = make_frame(
        Av1ObuType::Frame,
        &[0x10, 0, 0xc3, 0x80, 0, 0, 0x24, 0, 0, 0],
    );
    let mut separate = make_frame(
        Av1ObuType::FrameHeader,
        &[0x10, 0, 0xdb, 0x80, 0, 0, 0x24, 0, 0, 8],
    );
    let report = Group::inspect_slice_with(&[0, 0, 0x2e, 0x2e], &mut combined);
    let tiles = report.parsed.unwrap().0;
    continuous(&report.tree);
    assert_eq!(tiles.len(), 2);
    for (index, prefix) in [0x80, 0xe0].into_iter().enumerate() {
        let tile = &tiles[index];
        let range = index + 2..index + 3;
        assert_eq!(tile.bounds.range, range);
        assert_eq!(tile.blocks.len(), 1);
        let b = &tile.blocks[0];
        assert_eq!(
            (b.x, b.y, b.width, b.height),
            ((index * 64) as u16, 0, 64, 64)
        );
        assert_eq!(b.available, [[false; 2]; 2]);
        assert!(!b.skip && b.transforms == (0..3));
        assert!(tile.levels.is_empty());
        let path = format!("tile[{index}].tile_data.symbols.block[{}].skip", index * 16);
        assert_eq!(
            report.tree.find_by_path(&path).unwrap().value,
            SyntaxValue::Bool(false)
        );
        let path = format!("tile[{index}].tile_data.symbols.trailing_one_bit");
        let bit = report.tree.find_by_path(&path).unwrap();
        assert_eq!(bit.span.byte_range(), range);
        assert_eq!(bit.span.start.to_wire_bits(), (index * 8 + 22) as u64);

        let group = [prefix, 0x2e];
        let mut c = ByteReader::new(group.as_slice());
        let next = read_tile_group(
            &mut c,
            &separate.h.clone(),
            index,
            false,
            |bounds, bytes, trace| {
                let actual = separate.read_tile(&bounds, index, &bytes, trace, &mut || false)?;
                let mut expected = tile.clone();
                expected.bounds.range = 1..2;
                expected.group = index;
                expected.blocks[0].group = index as u16;
                assert_eq!(actual, expected);
                Ok::<_, Error>(())
            },
        )
        .unwrap();
        assert_eq!(next, index + 1);
        assert!(c.is_empty());
    }
    combined.finish();
    separate.finish();
}
