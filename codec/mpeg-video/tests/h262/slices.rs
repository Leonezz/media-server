#[path = "access.rs"]
mod access;
#[cfg(feature = "decode")]
#[path = "inverse.rs"]
mod inverse;
#[cfg(feature = "decode")]
#[path = "pictures.rs"]
mod pictures;

use super::*;
use codec_mpeg_video::{
    VideoError,
    h262::{
        PictureCoding, PictureHeader,
        block::Level,
        slice::{Differential, MacroblockType, NonScalable, Prediction, Slice},
    },
};
use wire_codec::{ByteReader, WireDecodeWith, WireInspectWith};

// A sequence header and a replaceable picture make it possible to test
// the same payload in frame, field and alternative chroma contexts.
struct Input {
    headers: Headers,
    picture: PictureHeader,
    coding: PictureCoding,
}

impl Input {
    fn new(sequence: &[u8], ext: &[u8], picture: &[u8], coding: &[u8]) -> Self {
        let raw = [sequence, ext, picture, coding].concat();
        let headers = Headers::decode_exact(&raw[..]).unwrap();
        let Header::Picture(pic) = &headers.units()[2].header else {
            panic!()
        };
        let Header::Extension(ex) = &headers.units()[3].header else {
            panic!()
        };
        let ExtensionData::Coding(c) = &ex.data else {
            panic!()
        };
        Self {
            picture: pic.clone(),
            coding: *c,
            headers,
        }
    }

    fn context(&self) -> Result<NonScalable<'_>, VideoError> {
        NonScalable::try_new(
            self.headers.sequences().next().unwrap(),
            &self.picture,
            &self.coding,
        )
    }

    fn read(&self, raw: &[u8]) -> (Slice, SyntaxTree) {
        let ctx = self.context().unwrap();
        let plain = Slice::decode_with_exact(raw, ctx).unwrap();
        let report = Slice::inspect_slice_with(raw, ctx);
        assert_eq!(plain, report.parsed.unwrap());
        cover(&report.tree, raw.len());
        (plain, report.tree)
    }

    fn error(&self, raw: &[u8]) -> SyntaxTree {
        let ctx = self.context().unwrap();
        let mut reader = ByteReader::from_slice(raw);
        let err = Slice::decode_with(&mut reader, ctx)
            .unwrap_err()
            .diagnostic()
            .unwrap();
        let (report, tail) = Slice::inspect_prefix_with(Bytes::copy_from_slice(raw), ctx);
        let traced = report.parsed.unwrap_err().diagnostic().unwrap();
        assert_eq!(reader.remaining(), tail.len());
        assert_eq!(err.code(), traced.code());
        assert_eq!(err.fields(), traced.fields());
        assert!(!report.tree.diagnostics.is_empty());
        report.tree
    }

    fn invalid(&self, raw: &[u8], path: &str) {
        let t = self.error(raw);
        let node = t
            .find_by_path(path)
            .unwrap_or_else(|| panic!("{path} in {t}"));
        assert_eq!(node.status, NodeStatus::Invalid, "{t}");
        assert_eq!(node.span, t.diagnostics[0].span, "{t}");
    }
}

fn payload(row: u8, words: &str) -> Vec<u8> {
    let values = words
        .split_whitespace()
        .map(|word| (word.len() as u32, u64::from_str_radix(word, 2).unwrap()))
        .collect::<Vec<_>>();
    bits(row, &values)
}

// FFmpeg mpeg2video 16×16 I picture with six constant blocks of
// luma/chroma values 130, 126, 0, 255, 128 and 64.
const FIRST: &[u8] = b"\x00\x00\x01\x01\x2b\x6a\xbb\xe0\x37\xef\xf8\xbf\x3f\x80";

#[test]
fn ffmpeg_intra_slice_has_contiguous_block_spans_and_an_exact_boundary() {
    let input = Input::new(SEQUENCE, EXT, I, IC);
    let (s, t) = input.read(FIRST);
    assert_eq!((s.row(), s.quantiser_scale_code.get()), (0, 5));
    let [mb] = s.macroblocks() else { panic!() };
    assert_eq!(
        (mb.increment(), mb.column(), mb.macroblock_type),
        (1, 0, MacroblockType::Intra)
    );
    let dc = mb
        .blocks()
        .map(|(i, b)| (i, b.dc().unwrap().delta()))
        .collect::<Vec<_>>();
    assert_eq!(dc, [(0, 2), (1, -4), (2, -126), (3, 255), (4, 0), (5, -64)]);
    field(&t, "slice_vertical_position", 24, 8, 1);
    field(&t, "data.quantiser_scale_code", 32, 5, 5);
    field(
        &t,
        "data.macroblock[0].macroblock_address_increment",
        38,
        1,
        1,
    );
    field(&t, "data.macroblock[0].macroblock_type", 39, 1, 1);
    field(&t, "data.macroblock[0].block[0].dc.dct_dc_size", 40, 2, 1);
    let joined = [FIRST, SEQUENCE].concat();
    let ctx = input.context().unwrap();
    for split in 1..joined.len() {
        let (v, tail) = Slice::decode_with_prefix(split_at(&joined, split), ctx).unwrap();
        assert_eq!(v, s);
        assert!(tail.iter().eq(SEQUENCE));
    }
    let (report, tail) = Slice::inspect_prefix_with(Bytes::copy_from_slice(&joined), ctx);
    assert_eq!(report.parsed.unwrap(), s);
    assert_eq!(tail, SEQUENCE);
    cover(&report.tree, FIRST.len());
    assert!(Slice::decode_with_exact(&joined[..], ctx).is_err());
    assert!(Slice::inspect_slice_with(&joined, ctx).parsed.is_err());
    for end in 0..FIRST.len() {
        let t = input.error(&FIRST[..end]);
        assert!(
            t.nodes.iter().any(|n| n.status == NodeStatus::Truncated),
            "{end}: {t}"
        );
        assert_eq!(t.diagnostics[0].span.end, BitPos::new(end as u32, 0));
    }
}

#[test]
fn predictive_slice_preserves_address_gaps_signed_components_and_sparse_blocks() {
    let input = Input::new(SEQUENCE, EXT, P, PC);
    // f_code=2 in both axes. The second macroblock has no
    // transmitted vectors and selects block zero alone (Table B.9).
    let raw = payload(6, "00001 0 1 001 011 1 010 0 011 01 1010 1 0 10");
    let (s, t) = input.read(&raw);
    assert_eq!(s.row(), 5);
    let [a, b] = s.macroblocks() else { panic!() };
    assert_eq!(
        (a.increment(), a.column(), b.increment(), b.column()),
        (1, 0, 2, 2)
    );
    let [x, y] = a.forward.unwrap().first.axis;
    assert_eq!((x.motion_code.value(), x.motion_residual), (-1, Some(1)));
    assert_eq!((y.motion_code.value(), y.motion_residual), (1, Some(0)));
    assert!(a.blocks().next().is_none());
    assert!(b.forward.is_none() && b.backward.is_none());
    assert_eq!(b.macroblock_type.prediction(), Prediction::ZeroMotion);
    let mut it = b.blocks();
    let (index, block) = it.next().unwrap();
    assert_eq!(index, 0);
    let Level::Value(v) = block.coefficients().next().unwrap().level() else {
        panic!()
    };
    assert_eq!(v.get(), 1);
    assert!(it.next().is_none());
    field(
        &t,
        "data.macroblock[0].motion_vectors[0].vector[0].axis[0].motion_code",
        42,
        3,
        3,
    );
    field(
        &t,
        "data.macroblock[0].motion_vectors[0].vector[0].axis[0].motion_residual",
        45,
        1,
        1,
    );
    field(
        &t,
        "data.macroblock[1].macroblock_address_increment",
        50,
        3,
        3,
    );
    field(
        &t,
        "data.macroblock[1].coded_block_pattern.coded_block_pattern_420",
        55,
        4,
        10,
    );
    field(
        &t,
        "data.macroblock[1].block[0].coefficient[0].dct_coeff",
        59,
        1,
        1,
    );
}

#[test]
fn bidirectional_prediction_selects_the_correct_range_for_each_direction() {
    let input = Input::new(SEQUENCE, EXT, B, BC);
    // Forward f_code=1 omits both residuals, backward f_code=2
    // includes a residual only on the non-zero horizontal axis.
    let (s, t) = input.read(&payload(1, "00101 0 1 10 010 011 0011 0 1"));
    let [mb] = s.macroblocks() else { panic!() };
    assert_eq!(mb.macroblock_type.prediction(), Prediction::Bidirectional);
    let f = mb.forward.unwrap().first.axis;
    let b = mb.backward.unwrap().first.axis;
    assert_eq!(f.map(|a| a.motion_code.value()), [1, -1]);
    assert_eq!(f.map(|a| a.motion_residual), [None, None]);
    assert_eq!(b.map(|a| a.motion_code.value()), [-2, 0]);
    assert_eq!(b.map(|a| a.motion_residual), [Some(0), None]);
    field(
        &t,
        "data.macroblock[0].motion_vectors[1].vector[0].axis[0].motion_residual",
        51,
        1,
        0,
    );
}

fn interlaced(picture: &[u8], coding: &[u8]) -> Input {
    let mut ext = EXT.to_vec();
    ext[5] &= !0x08;
    let mut input = Input::new(SEQUENCE, &ext, picture, coding);
    input.coding.progressive_frame = false;
    input.coding.chroma_420_type = false;
    input.coding.frame_pred_frame_dct = false;
    input
}

#[test]
fn field_pairs_split_motion_and_dual_prime_have_distinct_vector_syntax() {
    let mut input = interlaced(P, PC);
    for (picture, mode) in [
        (PictureStructure::Frame, "01"),
        (PictureStructure::TopField, "10"),
        (PictureStructure::BottomField, "10"),
    ] {
        input.coding.picture_structure = picture;
        let ctx = input.context().unwrap();
        assert_eq!(ctx.columns(), 10);
        assert_eq!(
            ctx.rows(),
            if picture == PictureStructure::Frame {
                6
            } else {
                3
            }
        );
        let (s, t) = input.read(&payload(1, &format!("00001 0 1 001 {mode} 0 1 1 1 1 1")));
        let f = s.macroblocks()[0].forward.unwrap();
        assert_eq!(f.first.motion_vertical_field_select, Some(false));
        assert_eq!(f.second.unwrap().motion_vertical_field_select, Some(true));
        field(
            &t,
            "data.macroblock[0].motion_vectors[0].vector[1].axis[1].motion_code",
            49,
            1,
            1,
        );
        let (dual, t) = input.read(&payload(2, "00001 0 1 001 11 1 10 1 11"));
        let f = dual.macroblocks()[0].forward.unwrap();
        assert!(f.first.motion_vertical_field_select.is_none() && f.second.is_none());
        assert_eq!(
            f.first.axis.map(|a| a.dmvector),
            [Some(Differential::PlusOne), Some(Differential::MinusOne)]
        );
        field(
            &t,
            "data.macroblock[0].motion_vectors[0].vector[0].axis[1].dmvector",
            48,
            2,
            3,
        );
    }
    let (s, _) = input.read(&payload(3, "00001 0 1 001 01 1 1 1"));
    let f = s.macroblocks()[0].forward.unwrap();
    assert!(f.second.is_none());
    assert_eq!(f.first.motion_vertical_field_select, Some(true));
    input.invalid(
        &payload(4, "00001 0 1 001 01 1 1 1"),
        "slice_vertical_position",
    );
    input.invalid(
        &payload(1, "00001 0 1 001 00"),
        "data.macroblock[0].field_motion_type",
    );
    let b = interlaced(B, BC);
    b.invalid(
        &payload(1, "00001 0 1 10 11"),
        "data.macroblock[0].frame_motion_type",
    );
    b.invalid(
        &payload(1, "00001 0 1 10 00"),
        "data.macroblock[0].frame_motion_type",
    );
}

const DC: &str = "100 10 100 10 100 10 100 10 00 10 00 10";

#[test]
fn extension_concealment_field_dct_and_updated_scale_are_independent() {
    let mut input = interlaced(P, PC);
    input.coding.concealment_motion_vectors = true;
    // Slice ID 37, one information byte, intra + quant, field DCT,
    // macroblock scale 19, two zero concealment components and marker.
    let header = "00001 1 1 1 100101 1 10110101 0 1 000001 1 10011 1 1";
    let (s, t) = input.read(&payload(2, &format!("{header} 1 {DC}")));
    let mb = &s.macroblocks()[0];
    assert_eq!(mb.dct_type, Some(true));
    assert!(mb.motion_mode.is_none() && mb.forward.is_some());
    assert_eq!(mb.quantiser_scale_code.unwrap().get(), 19);
    assert_eq!(mb.blocks().count(), 6);
    assert_eq!(s.extra_information_slice, [181]);
    assert!(!format!("{s:?}").contains("181"));
    assert_eq!(s.extension.unwrap().slice_picture_id, Some(37));
    field(&t, "data.extension.slice_picture_id", 40, 6, 37);
    field(&t, "data.extra[0].extra_information_slice", 47, 8, 181);
    field(&t, "data.macroblock[0].quantiser_scale_code", 64, 5, 19);
    input.invalid(
        &payload(2, &format!("{header} 0 {DC}")),
        "data.macroblock[0].marker_bit",
    );
    input.invalid(
        &payload(1, "00001 1 0 0 000001 0"),
        "data.extension.slice_picture_id",
    );
    input.invalid(
        &payload(1, "00001 1 1 0 000000 0 1 001 10 1 1"),
        "data.macroblock[0].macroblock_type",
    );
    input.invalid(
        &payload(1, "00001 0 1 000001 0 00000"),
        "data.macroblock[0].quantiser_scale_code",
    );
}

#[test]
fn extended_chroma_patterns_select_only_the_indexed_block() {
    for (code, word, index) in [(0x8c, "10", 6), (0x8e, "000001", 11)] {
        let mut ext = EXT.to_vec();
        ext[5] = code;
        let mut input = Input::new(SEQUENCE, &ext, P, PC);
        input.coding.chroma_420_type = false;
        let (s, t) = input.read(&payload(
            1,
            &format!("00001 0 1 01 000000001 {word} 1 0 10"),
        ));
        let mb = &s.macroblocks()[0];
        let p = mb.pattern().unwrap();
        assert_eq!(
            (0..=u8::MAX).filter(|&i| p.coded(i)).collect::<Vec<_>>(),
            [index]
        );
        assert_eq!(mb.blocks().map(|(i, _)| i).collect::<Vec<_>>(), [index]);
        field(
            &t,
            &format!("data.macroblock[0].block[{index}].coefficient[0].dct_coeff"),
            50 + word.len(),
            1,
            1,
        );
    }
    let input = Input::new(SEQUENCE, EXT, P, PC);
    input.invalid(
        &payload(1, "00001 0 1 01 000000001"),
        "data.macroblock[0].coded_block_pattern.coded_block_pattern_420",
    );
}

#[test]
fn tall_frame_combines_row_extension_and_multiple_address_escapes() {
    let mut ext = EXT.to_vec();
    ext[6] = 0xa0; // one upper size bit each, 4256×4192
    let input = Input::new(SEQUENCE, &ext, P, PC);
    let c = input.context().unwrap();
    assert_eq!((c.columns(), c.rows()), (266, 262));
    let raw = payload(6, "010 00001 0 00000001000 00000001000 011 001 1 1");
    let (s, t) = input.read(&raw);
    let [mb] = s.macroblocks() else { panic!() };
    assert_eq!((s.row(), mb.increment(), mb.column()), (261, 68, 67));
    field(&t, "data.slice_vertical_position_extension", 32, 3, 2);
    field(
        &t,
        "data.macroblock[0].macroblock_address_increment",
        63,
        3,
        3,
    );
    let mut bad = raw;
    bad[3] = 7;
    input.invalid(&bad, "data.slice_vertical_position_extension");
    bad[3] = 129;
    input.invalid(&bad, "slice_vertical_position");
}

#[test]
fn invalid_addresses_stop_at_the_first_impossible_word() {
    let input = Input::new(SEQUENCE, EXT, P, PC);
    input.invalid(
        &payload(1, "00001 0 00000001000"),
        "data.macroblock[0].macroblock_escape",
    );
    input.invalid(
        &payload(1, "00001 0 00001010"),
        "data.macroblock[0].macroblock_address_increment",
    );
    // Tenth column then another macroblock in the same row.
    input.invalid(
        &payload(1, "00001 0 00001011 001 1 1 1"),
        "data.macroblock[1].macroblock_address_increment",
    );
    let intra = Input::new(SEQUENCE, EXT, I, IC);
    intra.invalid(
        &payload(1, &format!("00001 0 1 1 {DC} 011")),
        "data.macroblock[1].macroblock_address_increment",
    );
    let bidirectional = Input::new(SEQUENCE, EXT, B, BC);
    bidirectional.invalid(
        &payload(1, &format!("00001 0 1 00011 {DC} 011")),
        "data.macroblock[1].macroblock_address_increment",
    );
    input.invalid(
        &payload(1, "00000 0 1 001 1 1"),
        "data.quantiser_scale_code",
    );
    input.invalid(
        &payload(0xb3, "00001 0 1 001 1 1"),
        "slice_vertical_position",
    );
    // A long zero run starts stuffing. Excess non-zero bits belong
    // neither to a new macroblock nor to the next start code.
    let mut bad = payload(1, "00001 0 1 001 1 1");
    bad.extend([0, 0, 0, 2]);
    input.invalid(&bad, "data.zero_bit");
}

#[test]
fn reserved_context_does_not_guess_vector_shape_or_block_count() {
    let mut field = interlaced(P, PC);
    field.coding.picture_structure = PictureStructure::BottomField;
    field.coding.progressive_frame = true;
    assert!(matches!(
        field.context(),
        Err(VideoError::Invalid {
            field: "progressive_frame",
            ..
        })
    ));
    let mut input = Input::new(SEQUENCE, EXT, P, PC);
    input.coding.picture_structure = PictureStructure::TopField;
    assert!(matches!(
        input.context(),
        Err(VideoError::Invalid {
            field: "frame_pred_frame_dct",
            ..
        })
    ));
    input.coding.frame_pred_frame_dct = false;
    assert!(input.context().is_err());
    input.coding.picture_structure = PictureStructure::try_from(0u8).unwrap();
    assert!(matches!(
        input.context(),
        Err(VideoError::Unsupported {
            field: "picture_structure",
            ..
        })
    ));
    let mut ext = EXT.to_vec();
    ext[5] = 0x88;
    let input = Input::new(SEQUENCE, &ext, P, PC);
    assert!(matches!(
        input.context(),
        Err(VideoError::Unsupported {
            field: "chroma_format",
            ..
        })
    ));
    let mut input = Input::new(SEQUENCE, EXT, P, PC);
    input.picture.picture_coding_type = PictureType::try_from(5u8).unwrap();
    assert!(matches!(
        input.context(),
        Err(VideoError::Unsupported {
            field: "picture_coding_type",
            ..
        })
    ));
}

#[test]
fn extra_information_budget_and_truncated_residuals_keep_their_own_diagnostics() {
    let input = Input::new(SEQUENCE, EXT, P, PC);
    let mut header = String::from("00001 1 0 0 000000 ");
    header.push_str(&"1 10101010 ".repeat(4096));
    let ctx = input.context().unwrap();
    let raw = payload(1, &format!("{header}0 1 001 1 1"));
    let report = Slice::inspect_slice_with(&raw, ctx);
    assert_eq!(report.parsed.unwrap().extra_information_slice.len(), 4096);
    let bad = payload(1, &format!("{header}1"));
    assert!(matches!(
        Slice::decode_with_exact(&bad[..], ctx),
        Err(VideoError::Limit { limit: 4096, .. })
    ));
    input.error(&bad);
    // Code -1 ends exactly at the byte boundary before the residual.
    let raw = payload(1, "00001 0 0011 001 011");
    let t = input.error(&raw);
    let n = t
        .find_by_path("data.macroblock[0].motion_vectors[0].vector[0].axis[0].motion_residual")
        .unwrap();
    assert_eq!(n.status, NodeStatus::Truncated);
    assert_eq!(n.span.start, BitPos::new(6, 0));
    assert_eq!(t.diagnostics[0].span, n.span);
}

#[test]
fn tree_budget_cannot_bypass_the_final_macroblock_or_hide_its_decode_error() {
    let mut ext = EXT.to_vec();
    ext[6] = 0x80;
    let input = Input::new(SEQUENCE, &ext, P, PC);
    let ctx = input.context().unwrap();
    let block = format!("1 0 {}10 ", "11 0 ".repeat(63));
    let mb = format!("1 01 001100 {}", block.repeat(6));
    let words = format!("00001 0 {}", mb.repeat(190));
    let raw = payload(1, &words);
    let report = Slice::inspect_slice_with(&raw, ctx);
    assert!(report.tree.output_budget_exhausted);
    assert_eq!(
        report.parsed.unwrap(),
        Slice::decode_with_exact(&raw[..], ctx).unwrap()
    );
    drop(report.tree);
    let bad = payload(1, &format!("{words}1 000001 00000"));
    let report = Slice::inspect_slice_with(&bad, ctx);
    assert!(report.tree.output_budget_exhausted);
    let error = report.parsed.unwrap_err().diagnostic().unwrap();
    assert_eq!(error.code(), "mpeg_video.invalid");
    assert_eq!(
        error.fields(),
        Slice::decode_with_exact(&bad[..], ctx)
            .unwrap_err()
            .diagnostic()
            .unwrap()
            .fields()
    );
}

#[test]
fn escape_prefix_distinguishes_incomplete_from_first_impossible_bit() {
    let mut seq = SEQUENCE.to_vec();
    seq[4] = 0x28; // 640 pixels or 40 macroblocks per row
    let input = Input::new(&seq, EXT, P, PC);
    let path = "data.macroblock[0].macroblock_escape";
    for (header, available) in [
        ("00001 0", 10),
        ("00001 1 0 0 000000 0", 9),
        ("00001 1 0 0 000000 1 10110101 0", 8),
        ("00001 1 0 0 000000 1 10110101 1 10110101 0", 7),
    ] {
        let raw = payload(1, &format!("{header} 00000001000 1 001 1 1"));
        let (slice, _) = input.read(&raw);
        assert_eq!(slice.macroblocks()[0].column(), 33);
        let start = 32 + header.split_whitespace().map(str::len).sum::<usize>();
        let end = start + available;
        assert!(end.is_multiple_of(8));
        let t = input.error(&raw[..end / 8]);
        let n = t.find_by_path(path).unwrap_or_else(|| panic!("{t}"));
        assert_eq!(n.status, NodeStatus::Truncated);
        assert_eq!(n.span.start, BitPos::from_total_bits(0, start));
        assert_eq!(n.span.end, BitPos::from_total_bits(0, end));
        assert_eq!(n.span, t.diagnostics[0].span);
    }
    for (word, consumed) in [
        ("00000000000", 8),
        ("00000001111", 9),
        ("00000001010", 10),
        ("00000001001", 11),
    ] {
        let t = input.error(&payload(1, &format!("00001 0 {word} 1 001 1 1")));
        let n = t.find_by_path(path).unwrap_or_else(|| panic!("{t}"));
        assert_eq!(n.status, NodeStatus::Invalid);
        assert_eq!(n.span.start, BitPos::from_total_bits(0, 38));
        assert_eq!(n.span.wire_bits(), consumed);
        assert_eq!(n.span, t.diagnostics[0].span);
    }
}
