use super::*;
use codec_mpeg_video::{
    VideoResult,
    h262::{
        QuantMatrixExtension, QuantiserMatrix,
        decode::{Plane, Quantisers, ResidualSlice},
    },
};

impl Input {
    fn tables(&self) -> Quantisers {
        Quantisers::try_new(self.headers.sequences().next().unwrap()).unwrap()
    }
    fn reconstruct<'a>(
        &self,
        raw: &[u8],
        tables: &'a Quantisers,
    ) -> VideoResult<ResidualSlice<'a>> {
        ResidualSlice::decode(raw, self.context()?, tables)
    }
}

fn extra_chroma(picture: &[u8], coding: &[u8]) -> Input {
    let mut ext = EXT.to_vec();
    ext[5] = 0x8c;
    let mut input = Input::new(SEQUENCE, &ext, picture, coding);
    input.coding.chroma_420_type = false;
    input
}

#[test]
fn ffmpeg_dc_planes_match_source_before_any_picture_level_clipping() {
    let expected = [130, 126, 0, 255, 128, 64, 1, 254];
    let planes = [
        Plane::Luma,
        Plane::Luma,
        Plane::Luma,
        Plane::Luma,
        Plane::Cb,
        Plane::Cr,
        Plane::Cb,
        Plane::Cr,
    ];
    // Same construction as FIRST with yuv422p, -dc 11 and -intra_vlc 1.
    let second=b"\0\0\x01\x01\x2b\xe8\x37\x9f\x6f\xf0\x1e\xdf\xff\xf0\xc3\x7f\xcf\xfb\x7f\xc0\x3b\x7f\xf7\xc1\x80";
    let mut high = extra_chroma(I, IC);
    high.coding.intra_dc_precision = 3;
    high.coding.intra_vlc_format = true;
    for (input, raw, shift, count) in [
        (Input::new(SEQUENCE, EXT, I, IC), FIRST, 0, 6),
        (high, second.as_slice(), 3, 8),
    ] {
        let tables = input.tables();
        let context = input.context().unwrap();
        let slice = ResidualSlice::decode(split_at(raw, 5), context, &tables).unwrap();
        assert_eq!(slice.syntax(), &input.read(raw).0);
        let (mb, blocks) = slice.macroblocks().next().unwrap();
        assert_eq!(mb.column(), 0);
        assert_eq!(blocks.len(), count);
        for (i, b) in blocks.iter().enumerate() {
            assert_eq!(b.index() as usize, i);
            assert_eq!(b.plane(), planes[i]);
            assert_eq!(b.dc_multiplier(), Some(8 >> shift));
            assert_eq!(b.quantised()[0], expected[i] << shift);
            assert_eq!(b.dequantised()[0], expected[i] * 8);
            assert_eq!(b.dequantised()[63], 0);
            assert_eq!(b.transform_input()[63], 1);
            assert_eq!(b.samples(), [[expected[i]; 8]; 8]);
        }
    }
}

#[test]
fn dc_prediction_tracks_each_plane_and_resets_on_skips_inter_and_next_slice() {
    let input = Input::new(SEQUENCE, EXT, P, PC);
    let tables = input.tables();
    // +1 first luma, -1 Cb, +1 Cr, all other deltas zero.
    let inc = "00 1 10 100 10 100 10 100 10 01 0 10 01 1 10";
    let raw = payload(
        1,
        &format!("00001 0 1 00011 {inc} 1 00011 {inc} 011 00011 {inc} 1 001 1 1 1 00011 {DC}"),
    );
    let slice = input.reconstruct(&raw, &tables).unwrap();
    let dc = slice
        .macroblocks()
        .map(|(mb, blocks)| {
            (
                mb.column(),
                blocks.iter().map(|b| b.quantised()[0]).collect::<Vec<_>>(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        dc,
        [
            (0, vec![129, 129, 129, 129, 127, 129]),
            (1, vec![130, 130, 130, 130, 126, 130]),
            (3, vec![129, 129, 129, 129, 127, 129]),
            (4, vec![]),
            (5, vec![128; 6]),
        ]
    );
    for precision in 0..=3 {
        let mut fresh = Input::new(SEQUENCE, EXT, P, PC);
        fresh.coding.intra_dc_precision = precision;
        let first = payload(2, &format!("00001 0 011 00011 {DC}"));
        let s = fresh.reconstruct(&first, &tables).unwrap();
        let (_, blocks) = s.macroblocks().next().unwrap();
        assert!(
            blocks
                .iter()
                .all(|b| b.quantised()[0] == 128 << precision && b.samples() == [[128; 8]; 8])
        );
    }
}

#[test]
fn signed_scale_changes_and_saturation_precede_mismatch_and_idct() {
    let mut input = Input::new(SEQUENCE, EXT, P, PC);
    input.coding.q_scale_type = true;
    let tables = input.tables();
    // Level -1 in the DC position, then a new scale of 112 and
    // opposite escape extremes in separate macroblocks.
    let raw = payload(
        1,
        "01001 0 1 01 1010 1 1 10
        1 00001 11111 1010 000001 000000 011111111111 10
        1 01 1010 000001 000000 100000000001 10",
    );
    let slice = input.reconstruct(&raw, &tables).unwrap();
    let blocks = slice.macroblocks().map(|(_, b)| &b[0]).collect::<Vec<_>>();
    assert_eq!(
        blocks.iter().map(|b| b.scale()).collect::<Vec<_>>(),
        [10, 112, 112]
    );
    for (b, (level, dc, last)) in
        blocks
            .iter()
            .zip([(-1, -15, 0), (2047, 2047, 0), (-2047, -2048, 1)])
    {
        assert_eq!(b.dc_multiplier(), None);
        assert_eq!(b.quantised()[0], level);
        assert_eq!(b.dequantised()[0], dc);
        assert_eq!(b.transform_input()[63], last);
    }
    assert_eq!(blocks[0].samples(), [[-2; 8]; 8]);
    assert_eq!(blocks[1].samples(), [[256; 8]; 8]);
    assert_eq!(blocks[2].samples(), [[-256; 8]; 8]);
}

fn matrix(fill: u8) -> Box<QuantiserMatrix> {
    Box::new(QuantiserMatrix {
        coefficient: [fill; 64],
    })
}

fn empty() -> QuantMatrixExtension {
    QuantMatrixExtension {
        intra_quantiser_matrix: None,
        non_intra_quantiser_matrix: None,
        chroma_intra_quantiser_matrix: None,
        chroma_non_intra_quantiser_matrix: None,
    }
}

#[test]
fn matrix_download_always_uses_default_scan_and_negative_division_rounds_towards_zero() {
    let mut input = Input::new(SEQUENCE, EXT, P, PC);
    let mut table = matrix(16);
    table.coefficient[1] = 31;
    table.coefficient[2] = 19;
    let update = QuantMatrixExtension {
        non_intra_quantiser_matrix: Some(table),
        ..empty()
    };
    let tables = input.tables().updated(&update).unwrap();
    // First symbol after a run of one. Default and alternate raster
    // positions differ, matrix entries do not change with scan order.
    let raw = payload(1, "00001 0 1 01 1010 000001 000001 111111111111 10");
    for (alternate, pos, expected) in [(false, 1, -5), (true, 8, -3)] {
        input.coding.alternate_scan = alternate;
        let slice = input.reconstruct(&raw, &tables).unwrap();
        let (_, blocks) = slice.macroblocks().next().unwrap();
        let b = &blocks[0];
        assert_eq!((b.weights()[1], b.weights()[8]), (31, 19));
        assert_eq!(b.quantised()[pos], -1);
        assert_eq!(b.dequantised()[pos], expected);
        assert_eq!(b.dequantised().iter().filter(|&&v| v != 0).count(), 1);
        let actual = b.samples();
        if alternate {
            assert_eq!(actual, [-1, 0, 0, 0, 0, 0, 0, 1].map(|sample| [sample; 8]));
        } else {
            assert_eq!(actual, [[-1, -1, 0, 0, 0, 0, 1, 1]; 8]);
        }
    }
}

#[test]
fn matrix_updates_replace_only_the_selected_pairs_and_a_sequence_resets_both() {
    let input = extra_chroma(P, PC);
    let original = input.tables();
    let both = QuantMatrixExtension {
        non_intra_quantiser_matrix: Some(matrix(24)),
        chroma_non_intra_quantiser_matrix: Some(matrix(40)),
        ..empty()
    };
    let separate = original.updated(&both).unwrap();
    let common = separate
        .updated(&QuantMatrixExtension {
            non_intra_quantiser_matrix: Some(matrix(17)),
            ..empty()
        })
        .unwrap();
    let mut invalid = both.clone();
    invalid
        .chroma_non_intra_quantiser_matrix
        .as_mut()
        .unwrap()
        .coefficient[63] = 0;
    assert!(separate.updated(&invalid).is_err());
    assert!(
        separate
            .updated(&QuantMatrixExtension {
                intra_quantiser_matrix: Some(matrix(10)),
                ..empty()
            })
            .is_err()
    );
    let input420 = Input::new(SEQUENCE, EXT, P, PC);
    assert!(input420.tables().updated(&both).is_err());
    let raw = payload(1, "00001 0 1 01 0010000 00 1 0 10 1 0 10");
    assert!(input.reconstruct(&raw, &input420.tables()).is_err());
    for (tables, expected) in [
        (&separate, [24, 40]),
        (&common, [17, 17]),
        (&original, [16, 16]),
        (&input.tables(), [16, 16]),
    ] {
        let slice = input.reconstruct(&raw, tables).unwrap();
        let (_, blocks) = slice.macroblocks().next().unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(
            [blocks[0].plane(), blocks[1].plane()],
            [Plane::Luma, Plane::Cb]
        );
        assert_eq!([blocks[0].weights()[0], blocks[1].weights()[0]], expected);
    }
}

#[test]
fn reserved_levels_and_invalid_predictors_fail_after_syntax_without_changing_the_next_slice() {
    let input = Input::new(SEQUENCE, EXT, P, PC);
    let tables = input.tables();
    let reserved = payload(1, "00001 0 1 01 1010 000001 000000 100000000000 10");
    let high = payload(
        1,
        "00001 0 1 00011 1111110 10000000 10 100 10 100 10 100 10 00 10 00 10",
    );
    let low = payload(
        1,
        "00001 0 1 00011 1111110 01111110 10 100 10 100 10 100 10 00 10 00 10",
    );
    for (raw, code) in [
        (reserved, "mpeg_video.unsupported"),
        (high, "mpeg_video.dc_prediction"),
        (low, "mpeg_video.dc_prediction"),
    ] {
        input.read(&raw);
        let error = input.reconstruct(&raw, &tables).unwrap_err();
        assert!(matches!(error, VideoError::Block(_)));
        assert!(std::error::Error::source(&error).is_some());
        assert_eq!(error.diagnostic().unwrap().code(), code);
    }
    let valid = payload(2, &format!("00001 0 1 00011 {DC}"));
    assert!(input.reconstruct(&valid, &tables).is_ok());
}

#[test]
fn mismatch_flips_the_last_odd_coefficient_down_even_when_negative() {
    let mut input = Input::new(SEQUENCE, EXT, P, PC);
    let tables = input.tables();
    // First +1 then a run of 62 and a final -1. With scale 2 both
    // dequantized magnitudes are 3. The sum is even before correction.
    let raw = payload(1, "00001 0 1 01 1010 1 0 000001 111110 111111111111 10");
    for alternate in [false, true] {
        input.coding.alternate_scan = alternate;
        let s = input.reconstruct(&raw, &tables).unwrap();
        let (_, b) = s.macroblocks().next().unwrap();
        assert_eq!(b[0].quantised()[63], -1);
        assert_eq!(b[0].dequantised()[63], -3);
        assert_eq!(b[0].transform_input()[63], -4);
        assert_eq!(b[0].transform_input()[0], 3);
    }
}
