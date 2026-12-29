mod support;
#[path = "blocks/visual.rs"]
mod visual;
use bytes::Bytes;
use codec_mpeg_video::{
    VideoError, VideoResult,
    h262::block::{Block, Coding, Coefficient, Component, IntraVlc, Level},
};
use support::{cover, field, split_at};
use wire_codec::{
    BitCoding, BitCursor, BitHit, BitInspectWith, BitPos, BitRead, ByteCursor, ByteReader,
    MsbBitReader, NodeStatus, StructSchema, SyntaxTree, SyntaxValue, WireInspectWith, WireSchema,
};

const LUMA: Coding = Coding::Intra {
    component: Component::Luma,
    table: IntraVlc::Zero,
};
const CHROMA: Coding = Coding::Intra {
    component: Component::Chroma,
    table: IntraVlc::One,
};
const INTER: Coding = Coding::NonIntra;

// Make block prefix boundaries observable, including a possible partial
// byte belonging to the following symbol.
#[derive(Debug, PartialEq, Eq, WireSchema)]
#[wire(local, doc = "Bounded block test fixture with independent suffix.")]
#[wire_scope(block, local, doc = "One coded block and an independent suffix.")]
struct Probe<T> {
    #[wire(skip)]
    parsed: T,
    /// Remaining input after EOB or LAST.
    #[wire(local)]
    suffix: u8,
}

impl<T, M> WireInspectWith<M> for Probe<T>
where
    T: BitInspectWith<M, Error = VideoError>,
{
    type Error = VideoError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, coding: M) -> VideoResult<Self> {
        c.msb_bits(Self::F.block, c.remaining(), |b| {
            let parsed = T::decode_traced_bits_with(b, coding)?;
            let tail = b.available_bits_up_to(9);
            assert!(tail <= 8, "unexpected end of block");
            let suffix = if tail == 0 {
                0
            } else {
                b.u8_bits(Self::F.suffix, tail as u32)?
            };
            Ok(Self { parsed, suffix })
        })
    }
}

fn bytes(stream: &str) -> Bytes {
    let bits: Vec<_> = stream.split_whitespace().flat_map(str::bytes).collect();
    let (words, rest) = bits.as_chunks::<8>();
    assert!(rest.is_empty());
    words
        .iter()
        .map(|word| {
            word.iter().fold(0, |v, &bit| {
                (v << 1)
                    | match bit {
                        b'0' => 0,
                        b'1' => 1,
                        _ => unreachable!(),
                    }
            })
        })
        .collect::<Vec<u8>>()
        .into()
}

impl<T: std::fmt::Debug + Eq> Probe<T> {
    fn parsed<M: Copy>(raw: Bytes, coding: M, bits: usize) -> (T, SyntaxTree)
    where
        T: BitInspectWith<M, Error = VideoError>,
    {
        let report = Self::inspect_bytes_with(raw.clone(), coding);
        let parsed = report.parsed.unwrap();
        cover(&report.tree, raw.len());
        let mut plain = MsbBitReader::new(&raw);
        assert_eq!(
            T::decode_traced_bits_with(&mut plain, coding).unwrap(),
            parsed.parsed
        );
        assert_eq!(plain.position_bits(), bits);
        if plain.remaining_bits() > 0 {
            let count = plain.remaining_bits();
            assert_eq!(
                u64::from(parsed.suffix),
                plain.read_bits(count as u32).unwrap()
            );
        }
        for split in 1..raw.len() {
            let mut cursor = ByteReader::new(split_at(&raw, split));
            assert_eq!(Self::decode_wire_with(&mut cursor, coding).unwrap(), parsed);
            assert_eq!(cursor.remaining(), 0);
        }
        (parsed.parsed, report.tree)
    }

    fn rejected<M: Copy>(raw: Bytes, coding: M) -> SyntaxTree
    where
        T: BitInspectWith<M, Error = VideoError>,
    {
        let report = Self::inspect_bytes_with(raw.clone(), coding);
        let mut cursor = ByteReader::from_bytes(raw.clone());
        let plain = Self::decode_wire_with(&mut cursor, coding).unwrap_err();
        assert_eq!(plain.to_string(), report.parsed.unwrap_err().to_string());
        assert!(!report.tree.diagnostics.is_empty());
        let mut direct = MsbBitReader::new(&raw);
        let err = T::decode_traced_bits_with(&mut direct, coding).unwrap_err();
        assert_eq!(err.to_string(), plain.to_string());
        let span = report.tree.diagnostics[0].span;
        // Fixed-width reads are atomic. A truncation diagnostic includes
        // the uncommitted suffix, whereas a VLC consumes the known prefix.
        let at = BitPos::from_total_bits(0, direct.position_bits());
        if at != span.end {
            assert_eq!(at, span.start);
            assert_eq!(span.end, BitPos::new(raw.len() as u32, 0));
            assert!(report.tree.nodes.iter().any(|n| n.span == span
                && n.status == NodeStatus::Truncated
                && matches!(n.coding, BitCoding::Bits(_) | BitCoding::SignedBits(_))));
        }
        report.tree
    }
}

type Check = Probe<Block>;

fn values(block: &Block) -> Vec<(u8, i16)> {
    block
        .coefficients()
        .map(|v| {
            (
                v.run(),
                match v.level() {
                    Level::Value(n) => n.get(),
                    Level::Reserved => panic!("reserved"),
                },
            )
        })
        .collect()
}

#[test]
fn first_non_intra_ten_is_positive_one_and_the_next_ten_is_end() {
    let (b, t) = Check::parsed(bytes("1 0 11 1 10 1"), INTER, 7);
    assert_eq!(b.dc(), None);
    assert_eq!(values(&b), [(0, 1), (0, -1)]);
    for (i, pos, len, code) in [(0, 0, 1, 1), (1, 2, 2, 3), (2, 5, 2, 2)] {
        let path = format!("block.coefficient[{i}].dct_coeff");
        field(&t, &path, pos, len, code);
        assert_eq!(t.find_by_path(&path).unwrap().coding, BitCoding::Vlc);
    }
    let sign = t.find_by_path("block.coefficient[1].sign").unwrap();
    assert_eq!(sign.value, SyntaxValue::Bool(true));
    assert_eq!(sign.span.start, BitPos::new(0, 4));
    assert_eq!(t.node_at_bit(sign.span.start), BitHit::Node(sign.id));
}

#[test]
fn intra_dc_differential_and_ac_tables_are_independent() {
    let (b, t) = Check::parsed(bytes("101 001 0100 1 10 101"), LUMA, 13);
    let dc = b.dc().unwrap();
    assert_eq!((dc.size(), dc.raw(), dc.delta()), (3, 1, -6));
    assert_eq!(values(&b), [(0, -2)]);
    field(&t, "block.dc.dct_dc_size", 0, 3, 5);
    field(&t, "block.dc.dct_dc_differential", 3, 3, 1);
    field(&t, "block.coefficient[0].dct_coeff", 6, 4, 4);
    // The same pair uses 110s in table one.
    let (b, t) = Check::parsed(bytes("110 100 110 0 0110 11"), CHROMA, 14);
    assert_eq!(b.dc().unwrap().delta(), 4);
    assert_eq!(values(&b), [(0, 2)]);
    field(&t, "block.coefficient[0].dct_coeff", 6, 3, 6);
    let (b, t) = Check::parsed(bytes("00 0110 11"), CHROMA, 6);
    assert_eq!(b.dc().unwrap().delta(), 0);
    assert!(b.coefficients().next().is_none());
    assert!(t.find_by_path("block.dc.dct_dc_differential").is_none());
}

#[test]
fn escape_run_and_signed_level_are_checked_before_the_next_symbol() {
    for (word, expected) in [
        ("100000000001", -2047),
        ("011111111111", 2047),
        ("111111111111", -1),
    ] {
        let (b, t) = Check::parsed(bytes(&format!("000001 111111 {word} 10 101010")), INTER, 26);
        assert_eq!(values(&b), [(63, expected)]);
        assert!(matches!(
            b.coefficients().next(),
            Some(Coefficient::Escape(_))
        ));
        field(&t, "block.coefficient[0].run", 6, 6, 63);
        let level = t.find_by_path("block.coefficient[0].signed_level").unwrap();
        assert_eq!(level.value, SyntaxValue::Int(expected.into()));
        assert_eq!(level.span.start, BitPos::new(1, 4));
        assert_eq!(level.span.end, BitPos::new(3, 0));
        field(&t, "block.coefficient[1].dct_coeff", 24, 2, 2);
    }
    let (b, _) = Check::parsed(bytes("000001 000000 100000000000 10 000000"), INTER, 26);
    assert_eq!(b.coefficients().next().unwrap().level(), Level::Reserved);
    for (s, mode, name) in [
        (
            "000001 000000 000000000000 10 000000",
            INTER,
            "coefficient[0].signed_level",
        ),
        ("100 000001 111111 0", LUMA, "coefficient[0].run"),
        (
            "000001 111111 000000000001 11 0 10 111",
            INTER,
            "coefficient[1].dct_coeff",
        ),
        ("0000000000000000", INTER, "coefficient[0].dct_coeff"),
    ] {
        let t = Check::rejected(bytes(s), mode);
        let n = t.find_by_path(&format!("block.{name}")).unwrap();
        assert_eq!(n.status, NodeStatus::Invalid);
        assert_eq!(n.span, t.diagnostics[0].span);
    }
}

#[test]
fn full_block_still_requires_eob_and_never_consumes_the_next_block() {
    let words = format!("10 {} 10 1010101", "110".repeat(63));
    let raw = bytes(&words);
    let (b, t) = Check::parsed(raw.clone(), INTER, 193);
    assert_eq!(values(&b), [(0, 1); 64]);
    field(&t, "block.coefficient[64].dct_coeff", 191, 2, 2);
    for end in 0..raw.len() {
        let tree = Check::rejected(raw.slice(..end), INTER);
        assert!(tree.nodes.iter().any(|n| n.status == NodeStatus::Truncated));
    }
    let bad = bytes("000001 111111 000000000001");
    for end in 1..bad.len() {
        let t = Check::rejected(bad.slice(..end), INTER);
        let path = if end == 1 { "run" } else { "signed_level" };
        let node = t
            .find_by_path(&format!("block.coefficient[0].{path}"))
            .unwrap();
        assert_eq!(node.status, NodeStatus::Truncated);
        assert_eq!(node.span, t.diagnostics[0].span);
    }
    let tree = Check::rejected(bad, INTER);
    let eob = tree.find_by_path("block.coefficient[1].dct_coeff").unwrap();
    assert_eq!(eob.status, NodeStatus::Truncated);
    assert_eq!(eob.span.start, BitPos::new(3, 0));
}

#[test]
fn largest_dc_differences_and_the_longest_codewords_keep_their_exact_spans() {
    let (b, t) = Check::parsed(
        bytes("111111111 00000000000 0000000000011011 0 10 1"),
        LUMA,
        39,
    );
    assert_eq!(b.dc().unwrap().delta(), -2047);
    assert_eq!(values(&b), [(31, 1)]);
    field(&t, "block.coefficient[0].dct_coeff", 20, 16, 27);
    assert_eq!(
        t.find_by_path("block.coefficient[0].dct_coeff")
            .unwrap()
            .formatted_value(),
        "0b0000000000011011"
    );
    let raw = bytes("1111111111 11111111111 0110 1111111");
    let (b, _) = Check::parsed(raw.clone(), CHROMA, 25);
    assert_eq!(b.dc().unwrap().delta(), 2047);
    for end in 1..raw.len() {
        let t = Check::rejected(raw.slice(..end), CHROMA);
        assert!(t.nodes.iter().any(|n| n.status == NodeStatus::Truncated));
    }
}

#[test]
fn consecutive_ffmpeg_blocks_have_no_byte_alignment_between_components() {
    // FFmpeg mpeg2video 16×16 I picture, constant 8×8 planes in block
    // order [130,126,0,255,128,64,1,254]. First slice byte 0x2b carries
    // quantiser, extra_bit_slice, address increment and macroblock type.
    for (table, shift, slice, expected) in [
        (
            IntraVlc::Zero,
            0,
            &b"\x6a\xbb\xe0\x37\xef\xf8\xbf\x3f\x80"[..],
            &[2, -4, -126, 255, 0, -64][..],
        ),
        (
            IntraVlc::One,
            3,
            &b"\xe8\x37\x9f\x6f\xf0\x1e\xdf\xff\xf0\xc3\x7f\xcf\xfb\x7f\xc0\x3b\x7f\xf7\xc1\x80"[..],
            &[2, -4, -126, 255, 0, -64, -127, 190][..],
        ),
    ] {
        let mut b = MsbBitReader::new(slice);
        for (i, &difference) in expected.iter().enumerate() {
            let component = if i < 4 {
                Component::Luma
            } else {
                Component::Chroma
            };
            let block =
                Block::decode_traced_bits_with(&mut b, Coding::Intra { component, table }).unwrap();
            assert_eq!(block.dc().unwrap().delta(), difference << shift);
            assert!(block.coefficients().next().is_none());
        }
        assert!(b.remaining_bits() < 8);
        assert_eq!(b.read_bits(b.remaining_bits() as u32).unwrap(), 0);
    }
}

#[test]
fn after_a_complete_scan_an_escape_is_invalid_before_its_run() {
    for raw in [&b"\x07\xf0\x01\x04"[..], &b"\x07\xf0\x01\x04\x00"[..]] {
        let mut bits = MsbBitReader::new(raw);
        let error = Block::decode_traced_bits_with(&mut bits, INTER).unwrap_err();
        assert!(
            matches!(
                error,
                VideoError::Invalid {
                    field: "coefficient position",
                    value: 64
                }
            ),
            "{error:?}"
        );
        assert_eq!(bits.position_bits(), 30);
        let tree = Check::rejected(Bytes::copy_from_slice(raw), INTER);
        let node = tree.find_by_path("block.coefficient[1].dct_coeff").unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(node.span, tree.diagnostics[0].span);
        assert_eq!(node.span.byte_range(), 3..4);
        assert!(tree.find_by_path("block.coefficient[1].run").is_none());
    }
}
