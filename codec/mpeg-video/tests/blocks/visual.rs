//! ISO/IEC 14496-2 ordinary VOP texture syntax.
use super::{Probe, bytes, field};
use codec_mpeg_video::visual::block::{Block, Coding, Component, EscapeMode};
use wire_codec::{
    BitCoding, BitInspectWith, BitPos, BitRead, MsbBitReader, NodeStatus, SyntaxValue,
};
type Check = Probe<Block>;

const LUMA: Coding = Coding::IntraDc {
    component: Component::Luma,
    ac_coded: true,
};
const CHROMA: Coding = Coding::IntraDc {
    component: Component::Chroma,
    ac_coded: false,
};
const INTRA: Coding = Coding::IntraTexture;
const INTER: Coding = Coding::Inter;

#[test]
fn last_stops_at_an_unaligned_boundary_and_intra_dc_can_be_texture() {
    let (block, t) = Check::parsed(bytes("10 01 1111 1 0111 0 10"), LUMA, 14);
    let dc = block.dc().unwrap();
    assert_eq!((dc.size(), dc.raw(), dc.delta()), (2, 1, -2));
    let collect = |b: &Block| {
        b.coefficients()
            .iter()
            .map(|v| (v.last(), v.run(), v.level().get(), v.escape()))
            .collect::<Vec<_>>()
    };
    assert_eq!(collect(&block), [(false, 0, -3, None), (true, 0, 1, None)]);
    field(&t, "block.dc.dct_dc_size", 0, 2, 2);
    field(&t, "block.dc.dct_dc_differential", 2, 2, 1);
    field(&t, "block.coefficient[0].tcoef", 4, 4, 15);
    field(&t, "block.coefficient[1].tcoef", 9, 4, 7);
    assert_eq!(
        t.find_by_path("block.coefficient[1].tcoef").unwrap().coding,
        BitCoding::Vlc
    );
    assert_eq!(
        t.find_by_path("block.coefficient[0].sign").unwrap().value,
        SyntaxValue::Bool(true)
    );
    for (mode, level) in [(INTRA, -3), (INTER, -2)] {
        let (b, _) = Check::parsed(bytes("1111 1 0111 0 101010"), mode, 10);
        assert!(b.dc().is_none());
        assert_eq!(collect(&b), [(false, 0, level, None), (true, 0, 1, None)]);
    }
}

#[test]
fn long_dc_consumes_a_required_marker_but_short_dc_does_not() {
    let (block, _) = Check::parsed(bytes("11 010101"), CHROMA, 2);
    assert_eq!(block.dc().unwrap().delta(), 0);
    assert!(block.coefficients().is_empty());
    let (b, t) = Check::parsed(bytes("00000001 10000000"), CHROMA, 16);
    assert_eq!(b.dc().unwrap().delta(), 128);
    assert!(t.find_by_path("dc.marker_bit").is_none());
    let (b, t) = Check::parsed(bytes("000000001 000000001 1 01111"), CHROMA, 19);
    assert_eq!(b.dc().unwrap().delta(), -510);
    assert_eq!(
        t.find_by_path("dc.marker_bit").unwrap().span.start,
        BitPos::new(2, 2)
    );
    let (b, _) = Check::parsed(bytes("000000000001 111111111111 1 0111111"), CHROMA, 25);
    assert_eq!(b.dc().unwrap().delta(), 4095);
    let bad = Check::rejected(bytes("000000001 000000001 0 11111"), CHROMA);
    assert_eq!(
        bad.find_by_path("dc.marker_bit").unwrap().status,
        NodeStatus::Invalid
    );
}

#[test]
fn each_escape_uses_the_selected_table_and_its_own_sign() {
    for (mode, maximum, longest) in [(INTRA, 8, 20), (INTER, 3, 40)] {
        let (b, t) = Check::parsed(bytes("0000011 0 0111 1 101"), mode, 13);
        let c = b.coefficients()[0];
        assert_eq!(
            (c.escape(), c.last(), c.run(), c.level().get()),
            (Some(EscapeMode::Level), true, 0, -maximum - 1)
        );
        field(&t, "coefficient[0].tcoef", 0, 7, 3);
        field(&t, "coefficient[0].escape_mode", 7, 1, 0);
        field(&t, "coefficient[0].event", 8, 4, 7);
        let (b, t) = Check::parsed(bytes("0000011 10 0111 0 11"), mode, 14);
        let c = b.coefficients()[0];
        assert_eq!(
            (c.escape(), c.last(), c.run(), c.level().get()),
            (Some(EscapeMode::Run), true, longest + 1, 1)
        );
        field(&t, "coefficient[0].escape_mode", 7, 2, 2);
        assert_eq!(
            t.find_by_path("coefficient[0].escape_mode")
                .unwrap()
                .formatted_value(),
            "0b10"
        );
        field(&t, "coefficient[0].event", 9, 4, 7);
    }
    // LMAX and RMAX also depend on LAST. This is not the final symbol.
    for (mode, level, run) in [(INTRA, 28, 15), (INTER, 13, 27)] {
        let (b, _) = Check::parsed(bytes("0000011 0 10 0 0111 0"), mode, 16);
        assert_eq!(b.coefficients()[0].level().get(), level);
        let (b, _) = Check::parsed(bytes("0000011 10 10 1 0111 0 1111111"), mode, 17);
        assert_eq!(b.coefficients()[0].run(), run);
        assert_eq!(b.coefficients()[0].level().get(), -1);
    }
}

#[test]
fn fixed_level_markers_and_truncation_have_physical_blame() {
    let raw = bytes("0000011 11 1 111111 1 100000000001 1 00");
    let (b, t) = Check::parsed(raw.clone(), INTER, 30);
    let c = b.coefficients()[0];
    assert_eq!(
        (c.escape(), c.run(), c.level().get()),
        (Some(EscapeMode::Fixed), 63, -2047)
    );
    field(&t, "coefficient[0].run", 10, 6, 63);
    let value = t.find_by_path("coefficient[0].level").unwrap();
    assert_eq!(value.value, SyntaxValue::Int(-2047));
    assert_eq!(value.span.start, BitPos::new(2, 1));
    assert_eq!(value.span.wire_bits(), 12);
    for end in 0..raw.len() {
        let trace = Check::rejected(raw.slice(..end), INTER);
        assert!(
            trace
                .nodes
                .iter()
                .any(|n| n.status == NodeStatus::Truncated)
        );
    }
    for (bits, field, position) in [
        ("0000011 11 1 000000 1 000000000000 1 11", "level", 17),
        ("0000011 11 1 000000 1 100000000000 1 11", "level", 17),
        ("0000011 11 1 000000 0 000000000001 1 11", "marker_bit", 16),
        ("0000011 11 1 000000 1 000000000001 0 11", "marker_bit", 29),
        ("0000011 0 0000011 1", "event", 8),
        ("0000011 10 0000011", "event", 9),
        ("0000011 11 0 111111", "run", 10),
        ("0000011 10 000001011111 000", "event", 9),
    ] {
        let t = Check::rejected(bytes(bits), INTER);
        let bad = t
            .nodes
            .iter()
            .find(|n| n.name() == field && n.status == NodeStatus::Invalid)
            .unwrap();
        assert_eq!(bad.span.start, BitPos::from_total_bits(0, position));
        assert!(t.diagnostics.iter().any(|d| d.span == bad.span));
    }
}

#[test]
fn separate_dc_occupies_one_position_and_last_must_fit() {
    let raw = bytes("011 0000011 11 1 111111 11111");
    let t = Check::rejected(raw, LUMA);
    assert_eq!(
        t.find_by_path("coefficient[0].run").unwrap().status,
        NodeStatus::Invalid
    );
    let dense = "100".repeat(63);
    let (b, _) = Check::parsed(bytes(&format!("{dense}01110 111111")), INTER, 194);
    assert_eq!(b.coefficients().len(), 64);
    let t = Check::rejected(bytes(&format!("{dense}10 1 11111111")), INTER);
    assert_eq!(
        t.find_by_path("coefficient[63].tcoef").unwrap().status,
        NodeStatus::Invalid
    );
}

#[test]
fn last_position_rejects_impossible_extensions_before_the_next_field() {
    // One five-bit and 62 three-bit events occupy slots 0..63. The next
    // ESC + run mode ends exactly on a byte boundary with one slot left.
    let prefix = format!("11110{}0000011", "100".repeat(62));
    for (tail, field, end) in [
        ("10", "escape_mode", 200),
        ("10 0111 0 111", "escape_mode", 200),
        ("11 0 1111111", "last", 201),
    ] {
        let data = bytes(&format!("{prefix} {tail}"));
        let t = Check::rejected(data.clone(), INTER);
        let bad = t.find_by_path(&format!("coefficient[63].{field}")).unwrap();
        assert_eq!(bad.status, NodeStatus::Invalid);
        assert_eq!(bad.span.end, BitPos::from_total_bits(0, end));
        assert!(matches!(
            Block::decode_traced_bits_with(&mut MsbBitReader::new(&data), INTER),
            Err(codec_mpeg_video::VideoError::Invalid {
                field: "coefficient_position",
                value: 64
            })
        ));
    }
    for (tail, bits, level) in [
        ("0 0111 0 1111", 204, 4),
        ("11 1 000000 1 111111111111 1 111", 221, -1),
    ] {
        let (b, _) = Check::parsed(bytes(&format!("{prefix} {tail}")), INTER, bits);
        assert_eq!(b.coefficients()[63].level().get(), level);
    }
}

#[test]
fn invalid_prefixes_stop_before_the_following_bits() {
    for (coding, bits, path, end) in [
        (LUMA, "00000000000 11111", "dc.dct_dc_size", 11),
        (CHROMA, "000000000000 1111", "dc.dct_dc_size", 12),
        (INTRA, "000000000 1111111", "coefficient[0].tcoef", 9),
        (
            INTER,
            "0000011 0 000000000 1111111",
            "coefficient[0].event",
            17,
        ),
    ] {
        let t = Check::rejected(bytes(bits), coding);
        let bad = t.find_by_path(path).unwrap();
        assert_eq!(bad.status, NodeStatus::Invalid);
        assert_eq!(bad.span.end, BitPos::from_total_bits(0, end));
    }
}

#[test]
fn long_luma_dc_and_fixed_nonterminal_levels_have_exact_boundaries() {
    let luma = Coding::IntraDc {
        component: Component::Luma,
        ac_coded: false,
    };
    let raw = bytes("00000000001 111111111111 1");
    let (block, t) = Check::parsed(raw.clone(), luma, 24);
    assert_eq!(block.dc().unwrap().delta(), 4095);
    assert_eq!(
        t.find_by_path("dc.marker_bit").unwrap().span.start,
        BitPos::new(2, 7)
    );
    for end in 0..raw.len() {
        let t = Check::rejected(raw.slice(..end), luma);
        assert!(t.nodes.iter().any(|n| n.status == NodeStatus::Truncated));
    }
    let (block, _) = Check::parsed(
        bytes("0000011 11 0 000000 1 011111111111 1 0111 0 11111"),
        INTER,
        35,
    );
    assert_eq!(block.coefficients()[0].level().get(), 2047);
    assert!(!block.coefficients()[0].last());
    assert_eq!(block.coefficients()[1].level().get(), 1);
}

#[test]
fn six_unaligned_dc_blocks_match_an_independent_ffmpeg_i_vop() {
    // ffmpeg -s 16x16 -pixel_format yuv420p -c:v mpeg4 -q:v 3 -threads 1.
    // Plane values in block order are 130, 126, 0, 255, 128 and 64.
    // The third DC predictor comes from above, not the preceding block.
    let mut b = MsbBitReader::new(b"\x10\x60\x71\xd2\x60\x5f\x40\xff\xe0\x5f\xbf");
    b.skip_bits(25).unwrap(); // VOP header and intra mode with no AC.
    for (index, delta) in [2, -4, -130, 255, 0, -64].into_iter().enumerate() {
        let component = if index < 4 {
            Component::Luma
        } else {
            Component::Chroma
        };
        let block = Block::decode_traced_bits_with(
            &mut b,
            Coding::IntraDc {
                component,
                ac_coded: false,
            },
        )
        .unwrap();
        assert_eq!(block.dc().unwrap().delta(), delta);
        assert!(block.coefficients().is_empty());
    }
    assert_eq!(b.remaining_bits(), 7);
    assert_eq!(b.read_bits(7).unwrap(), 0b011_1111);
}
