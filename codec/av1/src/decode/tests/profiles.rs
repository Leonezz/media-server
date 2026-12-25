//! Independently encoded low-overhead streams. Sample expectations were
//! obtained by decoding each stream with FFmpeg/libdav1d in its native
//! pixel format, without conversion to an 8-bit preview.
use wire_codec::{WireDecode, cicp::CicpMatrixCoefficients};

use super::*;
use crate::{
    decode::{Frame, PredictionDetail, Tap, Upscale},
    obu::{Av1Obu, Av1ObuType},
    seq::{Av1BitDepth, Av1Profile},
};

/// Replay the same OBUs through the syntax reader and the traced decoder.
fn replay(mut bytes: &[u8]) -> Vec<Unit> {
    let mut active = None;
    let mut pictures = Vec::new();
    while !bytes.is_empty() {
        let (obu, rest) = Av1Obu::decode_prefix(bytes).unwrap();
        let raw = &bytes[..bytes.len() - rest.len()];
        bytes = rest;
        match obu.header.obu_type {
            Av1ObuType::TemporalDelimiter => continue,
            Av1ObuType::SequenceHeader => {
                let seq = Av1SequenceHeader::from_obu(&obu).unwrap();
                let checked = Av1SequenceHeader::inspect_payload(&obu.payload);
                assert_eq!(checked.parsed.unwrap(), seq);
                assert!(!checked.tree.is_partial());
                active = Some((Decoder::new(seq.clone()).unwrap(), SyntaxReader::new(seq)));
                continue;
            }
            _ => {}
        }
        let (full, syntax) = active.as_mut().unwrap();
        let report = DecodedObu::inspect_slice_with(raw, request(full, &mut || false));
        let parsed = ParsedObu::decode_with_exact(
            raw,
            SyntaxRequest {
                reader: syntax,
                cancelled: &mut || false,
            },
        )
        .unwrap();
        let unit = report.parsed.unwrap();
        assert_eq!(report.tree.nodes[0].span.byte_range(), 0..raw.len());
        assert!(!report.tree.is_partial());
        assert_eq!(parsed.picture.is_some(), unit.picture.is_some());
        if let Some(picture) = unit.picture {
            let symbols = parsed.picture.unwrap();
            assert_eq!(symbols.header, picture.header);
            assert_eq!(symbols.redisplay, picture.redisplay);
            if let Some(inspect) = &picture.inspection {
                assert_eq!(inspect.tiles, symbols.tiles);
                assert!(!inspect.samples_limited());
                let samples = inspect.samples.as_ref().unwrap();
                let before = &samples.before;
                for (plane, p) in before.planes.iter().enumerate() {
                    let (x, y) = (p.width - 1, p.height - 1);
                    let (_, _, tx) = inspect.at(plane, x, y).unwrap();
                    assert_eq!(usize::from(tx.plane), plane);
                    assert!(inspect.at(plane, p.width, y).is_none());
                    assert!(inspect.at(plane, x, p.height).is_none());
                    assert!(inspect.prediction(plane, x, y).is_ok());
                }
            } else {
                assert!(picture.redisplay.is_some());
            }
            pictures.push(picture);
        }
    }
    pictures
}

fn uniform(frame: &Frame, values: [u16; 3]) {
    assert_eq!(frame.planes.len(), 3);
    for (p, value) in frame.planes.iter().zip(values) {
        assert!(p.rows().flatten().all(|&v| v == value));
    }
}

// FNV-1a over the native u16 samples, excluding stride and frame padding.
fn check_planes(frame: &Frame, expected: [u64; 3]) {
    assert_eq!(frame.planes.len(), 3);
    for (p, hash) in frame.planes.iter().zip(expected) {
        let actual = p.rows().flatten().fold(0xcbf29ce484222325u64, |a, &v| {
            (a ^ u64::from(v)).wrapping_mul(0x100000001b3)
        });
        assert_eq!(actual, hash);
    }
}

#[test]
fn monochrome_has_one_native_plane_in_every_stage() {
    // aomenc --monochrome --cpu-used=8 --cq-level=28 --lag-in-frames=0.
    // The 8/10-bit pictures also work with manually signaled profile 2.
    // All five streams were compared with dav1d (gray/gray10le/gray12le).
    let inter: &[u8] = &[
        0x32, 0x10, 0x30, 3, 0xc0, 0x80, 0, 0, 0x46, 0xb8, 0, 0, 9, 0, 8, 0, 0x76, 0x90,
    ];
    let key_8 = &[
        0x32, 0x0d, 0x10, 0, 0x8c, 0, 0, 8, 0, 0, 1, 0x10, 0xd3, 0x86, 0x10,
    ];
    let key_10 = &[
        0x32, 0x0d, 0x10, 0, 0x90, 0x80, 0, 8, 0, 0, 1, 0x10, 0xd3, 0x83, 0xd0,
    ];
    let key_12 = &[
        0x32, 0x0d, 0x10, 0, 0x91, 0, 0, 8, 0, 0, 1, 0x10, 0xd3, 0x85, 0x10,
    ];
    for (seq, key, depth, value) in [
        (&[0, 0, 0, 1, 0x9f, 0xf9, 0xb5, 0xf3, 0x44], key_8, 8, 81),
        (&[0, 0, 0, 1, 0x9f, 0xf9, 0xb5, 0xf3, 0xc4], key_10, 10, 324),
        (&[0x40, 0, 0, 1, 0x9f, 0xf9, 0xb5, 0xf3, 0x44], key_8, 8, 81),
        (
            &[0x40, 0, 0, 1, 0x9f, 0xf9, 0xb5, 0xf3, 0xa2],
            key_10,
            10,
            324,
        ),
        (
            &[0x40, 0, 0, 1, 0x9f, 0xf9, 0xb5, 0xf3, 0xe2],
            key_12,
            12,
            1301,
        ),
    ] {
        let mut full = decoder(seq);
        for bytes in [key.as_slice(), inter] {
            let report = DecodedObu::inspect_slice_with(bytes, request(&mut full, &mut || false));
            assert!(!report.tree.is_partial());
            let picture = report.parsed.unwrap().picture.unwrap();
            let display = picture.display.unwrap();
            assert_eq!((display.planes.len(), display.bit_depth), (1, depth));
            assert_eq!(display.planes[0].rows().flatten().count(), 256);
            assert!(display.planes[0].rows().flatten().all(|&v| v == value));
            let inspection = picture.inspection.unwrap();
            assert!(!inspection.samples_limited());
            let samples = inspection.samples.as_ref().unwrap();
            assert_eq!(samples.before.planes.len(), 1);
            assert!(samples.cell(0, 0, 0).is_some());
            assert!(samples.cell(1, 0, 0).is_none());
            for tile in &inspection.tiles {
                assert!(tile.blocks.iter().all(|b| !b.chroma));
                assert!(tile.transforms.iter().all(|t| t.plane == 0));
            }
            assert!(inspection.prediction(0, 15, 15).is_ok());
            assert!(inspection.at(1, 0, 0).is_none());
            assert!(inspection.cdef_index(1, 0, 0).is_none());
            assert!(matches!(
                inspection.prediction(1, 0, 0),
                Err(crate::decode::PredictionError::OutsidePicture)
            ));
        }
    }
}

#[test]
fn twelve_bit_chroma_survives_hidden_refresh_and_redisplay() {
    // Three 16x16 pictures from rav1e -s 8 --quantizer 112. The encoder
    // stores a hidden picture in slot 4 and displays it last.
    for (data, subsampling_x, values) in [
        (
            &[
                0x12, 0, 0x0a, 0x0a, 0x40, 0, 0, 0xf8, 0xcf, 0xfc, 0x42, 0x14, 0x62, 0xa0, 0x32,
                0x24, 0x10, 0, 0x93, 0x19, 0x99, 0x8b, 0xfe, 0xf5, 0x60, 0, 0x10, 0, 8, 0, 0, 0, 0,
                0, 0, 0, 0x61, 0x86, 0x18, 0x10, 0x1c, 0xe8, 0x15, 0xaf, 0x58, 0xa6, 0xd6, 7, 0xf8,
                0xc8, 0x5e, 0x80, 0x12, 0, 0x32, 0x15, 0x28, 9, 8, 0, 0x80, 2, 0, 0xef, 0x1b, 0x90,
                0x82, 0xf9, 0xed, 0x61, 4, 0x10, 0x40, 0x18, 0, 0x7a, 0xe8, 0x32, 0x15, 0x30, 0x0a,
                0x20, 1, 0x40, 0x10, 2, 0x2a, 0x43, 0x1d, 0xfd, 0xf1, 0xd4, 0xc2, 0x8a, 0x28, 0xa0,
                0x28, 0, 0x7a, 0xe8, 0x12, 0, 0x1a, 1, 0xc8,
            ]
            .as_slice(),
            true,
            [1294, 1437, 3841],
        ),
        (
            &[
                0x12, 0, 0x0a, 0x0a, 0x40, 0, 0, 0xf8, 0xcf, 0xfc, 0x42, 0x14, 0x61, 0x40, 0x32,
                0x23, 0x10, 2, 0x93, 0x19, 0xa4, 0x99, 0x8c, 0x30, 0, 8, 0, 4, 0, 0, 0, 0, 0, 0, 0,
                0x30, 0xc3, 0x0c, 8, 0x1c, 0xe8, 0x15, 0xaf, 0x58, 0x66, 0x13, 0x21, 0x54, 0xce,
                0x61, 0x70, 0x12, 0, 0x32, 0x15, 0x28, 9, 8, 0, 0x80, 2, 2, 0xef, 0x1b, 0xa0, 0x90,
                0x89, 0xfc, 0x61, 4, 0x10, 0x40, 0x18, 0, 0x7a, 0xe8, 0x32, 0x15, 0x30, 0x0a, 0x20,
                1, 0x40, 0x10, 6, 0x2a, 0x43, 0x43, 0x1b, 0x15, 0xf4, 0xc2, 0x8a, 0x28, 0xa0, 0x28,
                0, 0x7a, 0xe8, 0x12, 0, 0x1a, 1, 0xc8,
            ]
            .as_slice(),
            false,
            [1294, 1440, 3838],
        ),
    ] {
        let pictures = replay(data);
        assert_eq!(pictures.len(), 4);
        let hidden = &pictures[1];
        assert!(hidden.display.is_none());
        assert_eq!(hidden.refresh, 1 << 4);
        let shown = &pictures[3];
        assert_eq!(shown.redisplay, Some(4));
        assert!(Arc::ptr_eq(
            &hidden.reference,
            shown.display.as_ref().unwrap()
        ));
        for unit in &pictures {
            assert_eq!(unit.reference.bit_depth, 12);
            assert_eq!(
                (unit.color.subsampling_x, unit.color.subsampling_y),
                (subsampling_x, false)
            );
            let uv = &unit.reference.planes[1];
            assert_eq!(
                (uv.width, uv.height),
                (16 >> usize::from(subsampling_x), 16)
            );
            uniform(&unit.reference, values);
        }
    }
}

#[test]
fn professional_420_and_high_identity_preserve_depth_and_plane_order() {
    // aomenc --profile=2 --bit-depth=12 and aomenc --profile=1 with
    // CICP 1/13/0 respectively. Identity implies full-range G, B, R.
    let yuv = replay(&[
        0x12, 0, 0x0a, 0x0a, 0x40, 0, 0, 1, 0x9f, 0xf9, 0xb5, 0xf3, 0xc6, 0x10, 0x32, 0x16, 0x10,
        0, 0x91, 0, 0, 2, 0, 0, 0, 0, 0x57, 0xb6, 0xd8, 0x6b, 0x98, 0xe3, 0xbf, 0x91, 0xe7, 0xed,
        0xee, 0x80,
    ]);
    let frame = &yuv[0].reference;
    assert_eq!(frame.bit_depth, 12);
    assert_eq!((frame.planes[1].width, frame.planes[1].height), (8, 8));
    uniform(frame, [1301, 1447, 3830]);

    let rgb = replay(&[
        0x12, 0, 0x0a, 0x0c, 0x20, 0, 0, 1, 0x9f, 0xf9, 0xb5, 0xf3, 0x40, 0x43, 0x40, 8, 0x32,
        0x16, 0x10, 0, 0x8c, 0, 0, 2, 0, 0, 0, 0, 0x57, 0xb6, 0xd8, 0xb5, 0xec, 0x3c, 0x52, 0x0b,
        0x35, 0x80, 0x21, 0xb0,
    ]);
    let color = rgb[0].color;
    assert!(color.color_range && !color.subsampling_x && !color.subsampling_y);
    assert_eq!(color.matrix_coefficients, CicpMatrixCoefficients::Identity);
    uniform(&rgb[0].reference, [81, 90, 240]);
}

#[test]
fn split_422_tile_groups_commit_one_picture_and_keep_their_sample_coordinates() {
    // aomenc --sb-size=64 --tile-columns=1 --num-tile-groups=2.
    let pictures = replay(&[
        0x12, 0, 0x0a, 0x0a, 0x40, 0, 0, 3, 0x2f, 0xff, 0xcd, 0xaf, 0x98, 0x10, 0x1a, 0x0a, 0x10,
        0, 0xd8, 0xc0, 0, 0, 0x20, 0, 0, 8, 0x22, 0x0e, 0x80, 0, 0xeb, 0xc9, 0x56, 0x2b, 0x65,
        0xcd, 0x0a, 0x42, 0xe1, 0xb8, 0x59, 0x9e, 0x22, 0x0e, 0xe0, 0, 0xeb, 0xc9, 0x56, 0x2b,
        0x65, 0xcd, 0x0a, 0x42, 0xe1, 0xb8, 0x59, 0x9e, 0x12, 0, 0x1a, 0x10, 0x30, 3, 0xc0, 0x80,
        0, 0, 0x46, 0xdb, 0x80, 0, 0, 0x24, 0, 0, 8, 4, 0x22, 3, 0x80, 0x99, 0x10, 0x22, 3, 0xe0,
        0x99, 0x10, 0x12, 0, 0x1a, 0x10, 0x30, 5, 0xc1, 4, 0, 0, 0x46, 0xdb, 0x80, 0, 0, 0x24, 0,
        0, 8, 4, 0x22, 3, 0x80, 0x9c, 0xf0, 0x22, 3, 0xe0, 0x9c, 0xf0,
    ]);
    assert_eq!(pictures.len(), 3);
    for picture in pictures {
        uniform(&picture.reference, [81, 90, 240]);
        let inspect = picture.inspection.unwrap();
        assert_eq!(inspect.tiles.len(), 2);
        for plane in 1..3 {
            for (x, group) in [(31, 0), (32, 1)] {
                let (_, b, tx) = inspect.at(plane, x, 63).unwrap();
                assert_eq!(b.group, group);
                assert_eq!((tx.width, tx.height), (32, 32));
                assert!(inspect.prediction(plane, x, 63).is_ok());
            }
        }
    }
}

#[test]
fn subsampled_cfl_cdef_superres_and_restoration_use_distinct_axes() {
    // aomenc 10-bit waves at 160x144, --superres-mode=1 and denominator
    // 10 for all frames. Key CDEF strengths set to Y(7,2), UV(9,1)
    // before the independent decode to exercise directional remapping.
    let pictures = replay(include_bytes!("../../../tests/data/422-filters-10.obu"));
    let expected = [
        [0xec54e4fbe1287bed, 0x6764cb09cc6fd49e, 0xe0c68df81ead88a7],
        [0x6d456275b4de3db4, 0xfaf4b4a57403d968, 0x9d4cf29b28361f9b],
        [0x9b542e97f2613271, 0xe39639b4a58d3ece, 0x3cec28f191941cd],
        [0x83a27615b3460ff1, 0xcdc2b911cf134e8a, 0xc70dd36dee630033],
    ];
    assert_eq!(pictures.len(), expected.len());
    for (unit, hashes) in pictures.iter().zip(expected) {
        check_planes(unit.display.as_ref().unwrap(), hashes);
    }
    let key = &pictures[0];
    let inspect = key.inspection.as_ref().unwrap();
    let samples = inspect.samples.as_ref().unwrap();
    assert!(samples.stages.deblocked.is_some());
    assert!(samples.stages.enhanced.is_some());
    let uv = &samples.before.planes[1];
    assert_eq!((uv.width, uv.height), (64, 144));
    let output = &key.reference.planes[1];
    assert_eq!((output.width, output.height), (80, 144));
    assert_eq!(inspect.cdef_index(1, 16, 128), Some(0));
    let inputs = inspect.prediction(1, 16, 128).unwrap();
    let luma = inputs
        .iter()
        .find(|src| matches!(src.detail, PredictionDetail::Luma { .. }))
        .unwrap();
    let center = luma
        .reads
        .iter()
        .filter(|r| r.tap == Tap::Center)
        .map(|r| r.at.unwrap())
        .collect::<Vec<_>>();
    assert_eq!(center, [(32, 128), (33, 128)]);
    let reads = Upscale::new(&key.header, 1)
        .reads(samples, 1, 79, 143)
        .unwrap();
    assert!(
        reads
            .iter()
            .all(|read| read.at.is_some_and(|(x, y)| x < 64 && y == 143))
    );
    let unit = inspect.restoration_at(&key.header, 1, 79, 143).unwrap();
    assert_eq!(key.header.restoration.unit_size[1], 128);
    assert_eq!((unit.plane, unit.row), (1, 0));
    assert!(inspect.restoration_at(&key.header, 1, 80, 143).is_none());
}

#[test]
fn overlap_grain_affects_only_the_display_on_native_chroma_grids() {
    // Constant 68x50 inputs, aomenc --film-grain-test=11, CQ 28.
    // The reference hashes use the same independent decoder with -filmgrain 0.
    for (data, reference, hashes) in [
        (
            include_bytes!("../../../tests/data/422-grain-8.obu").as_slice(),
            [0xf7cf5b665ddcc8ad, 0x48ddbb0f80ca9885, 0xe37d6051d441f235],
            [
                [0x98b7ec718f8f4466, 0xafe25e8ce7ffbfa, 0x25aeb4c421a45c4b],
                [0x8e03ac873bf260ee, 0xc438bde062d6b3f6, 0xaa2394c1574c99e7],
            ],
        ),
        (
            include_bytes!("../../../tests/data/444-grain-10.obu").as_slice(),
            [0xdee71a6b6a253ce5, 0x66af74c07bc66145, 0xaf1d018f2a616272],
            [
                [0xc4d03bba44f93e02, 0x4c42c5a2b5e37ff5, 0x5b53ee3c4e4c0ed],
                [0x95a51e9fc18d1a25, 0x24ce0cd1203e2fd, 0x35e6c216d3db43eb],
            ],
        ),
    ] {
        let pictures = replay(data);
        assert_eq!(pictures.len(), hashes.len());
        for (picture, expected) in pictures.iter().zip(hashes) {
            assert!(picture.header.grain.as_ref().unwrap().overlap_flag);
            let display = picture.display.as_ref().unwrap();
            assert!(!Arc::ptr_eq(&picture.reference, display));
            check_planes(&picture.reference, reference);
            check_planes(display, expected);
        }
    }
}

#[test]
fn unsupported_profile_layouts_fail_before_allocating_planes() {
    let mut seq = Av1SequenceHeader::parse_payload(SEQ).unwrap();
    for (profile, depth, mono, sx, sy) in [
        (Av1Profile::Main, 12, false, true, true),
        (Av1Profile::Main, 8, false, false, false),
        (Av1Profile::High, 8, true, true, true),
        (Av1Profile::High, 10, false, true, false),
        (Av1Profile::Professional, 8, false, false, false),
        (Av1Profile::Professional, 10, false, true, true),
        (Av1Profile::Professional, 12, false, false, true),
    ] {
        seq.seq_profile = profile;
        seq.color_config.bit_depth = Av1BitDepth::try_from_u8(depth).unwrap();
        seq.color_config.mono_chrome = mono;
        seq.color_config.subsampling_x = sx;
        seq.color_config.subsampling_y = sy;
        assert!(matches!(
            Decoder::new(seq.clone()),
            Err(DecodeError::Unsupported)
        ));
        assert!(matches!(
            seq.to_obu(),
            Err(Av1CodecError::InvalidSequenceHeader { .. })
        ));
    }
}
