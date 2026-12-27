#![cfg(feature = "decode")]

use bytes::Bytes;
use codec_vvc::{
    VvcAccessUnit, VvcAccessUnitAssembler, VvcAnnexB, VvcChromaFormat,
    decode::{DecodeError, Decoder, HashCheck, HashMethod, Picture},
};
use sha2::{Digest, Sha256};
use wire_codec::WireDecode;

#[path = "support/refresh.rs"]
mod refresh;

const VTM: &[u8] = include_bytes!("../../../analyzer/inputs/tests/vtm.vvc");
// Generated with VVenC 1.14.0, --preset faster -t 1 --qp 28 -r 30,
// from 12 synthetic 128x96 8-bit 4:2:0 moving checkerboards. One IDR and
// eleven B pictures include leading pictures and non-monotonic POCs.
const VVENC: &[u8] = include_bytes!("vvenc-b.vvc");

fn assemble(bytes: &[u8]) -> Vec<VvcAccessUnit> {
    let mut parser = VvcAccessUnitAssembler::default();
    let mut units = Vec::new();
    for unit in VvcAnnexB::decode_exact(Bytes::copy_from_slice(bytes))
        .unwrap()
        .units()
    {
        units.extend(parser.push(unit.nal.clone(), ()).unwrap());
    }
    units.extend(parser.finish().unwrap());
    units
}

fn check(bytes: &[u8], pocs: &[i32], expected: &str) {
    let mut decoder = Decoder::default();
    let pictures = assemble(bytes)
        .iter()
        .map(|unit| decoder.decode(unit).unwrap().expect("coded picture"))
        .collect();
    check_samples(pictures, pocs, expected);
}

fn check_samples(mut pictures: Vec<Picture>, pocs: &[i32], expected: &str) {
    assert_eq!(pictures.iter().map(Picture::poc).collect::<Vec<_>>(), pocs);

    // Compare all visible samples in display order with an independent
    // FFmpeg decode (-pix_fmt yuv420p10le -f rawvideo), including chroma.
    pictures.sort_by_key(Picture::poc);
    let mut hash = Sha256::new();
    for pic in pictures {
        assert_eq!(pic.size(), (128, 96));
        assert_eq!(pic.bit_depth(), 10);
        assert_eq!(pic.chroma_format(), VvcChromaFormat::Yuv420);
        assert_eq!(pic.rows(3).len(), 0);
        for channel in 0..3 {
            let scale = if channel == 0 { 1 } else { 2 };
            assert_eq!(pic.rows(channel).len(), 96 / scale);
            for row in pic.rows(channel) {
                assert_eq!(row.len(), 128 / scale);
                for sample in row {
                    hash.update(sample.to_le_bytes());
                }
            }
        }
    }
    assert_eq!(format!("{:x}", hash.finalize()), expected);
}

#[test]
fn vtm_samples_match_independent_reconstruction() {
    let expected = "4c6b867b466d668946f6f3d57544be145afb9ea1c8596eed7d3e12b33b262c4a";
    check(VTM, &[0, 1, 2], expected);
    // Application metadata and future syntax cannot affect reconstructed pixels.
    let extended = [
        &VTM[..187],
        &[0, 0, 0, 1, 0, 0xe1, 0x80],
        &[0, 0, 0, 1, 0x40, 0x41, 0x80],
        &VTM[187..306],
        &[0, 0, 0, 1, 0, 0xf1, 0x80],
        &VTM[306..],
    ]
    .concat();
    check(&extended, &[0, 1, 2], expected);
}

#[test]
fn suffix_aps_does_not_hide_a_following_decoded_picture_hash() {
    let suffix = [&[0, 0, 0, 1, 0, 0x91][..], &VTM[150..162]].concat();
    for damaged in [None, Some(315), Some(331), Some(347)] {
        let mut source = VTM.to_vec();
        if let Some(i) = damaged {
            source[i] ^= 1;
        }
        let bytes = [&source[..306], &suffix, &source[306..]].concat();
        let units = assemble(&bytes);
        assert_eq!(units.len(), 3);
        let mut decoder = Decoder::default();
        for (i, unit) in units.iter().enumerate() {
            let picture = decoder.decode(unit).unwrap().expect("coded picture");
            let mismatch = if i == 0 { damaged } else { None };
            assert_eq!(
                picture.hash_checks().collect::<Vec<_>>(),
                [HashCheck::Compared {
                    method: HashMethod::Md5,
                    y: mismatch != Some(315),
                    chroma: Some([mismatch != Some(331), mismatch != Some(347)]),
                }]
            );
        }
    }
}

#[test]
fn leading_and_reordered_vvenc_pictures_match_independent_reconstruction() {
    check(
        VVENC,
        &[7, 3, 1, 0, 2, 5, 4, 6, 11, 9, 8, 10],
        "46caa97a9ed943e4864d0bed516c34bb06b663575883802a6d84466d9c5cc570",
    );
}

#[test]
fn only_a_cold_cra_skips_its_associated_rasl() {
    check(
        refresh::VVENC,
        &[
            15, 7, 3, 1, 0, 2, 5, 4, 6, 11, 9, 8, 10, 13, 12, 14, 31, 23, 19, 17, 16, 18, 21, 20,
            22, 27, 25, 24, 26, 29, 28, 30, 35, 33, 32, 34, 36,
        ],
        "d17290869204db0f742a462c9f78a5cedd1db1c2a6f347b3c8873be567fa8106",
    );
    let units = assemble(&refresh::VVENC[refresh::CRA_START..]);
    assert_eq!(units.len(), 21);
    assert!(units[0].is_decoding_refresh());
    assert!(!units[0].can_start_stream());
    let mut decoder = Decoder::default();
    assert!(matches!(
        decoder.decode(&units[1]),
        Err(DecodeError::MissingReference)
    ));
    let mut pictures = Vec::new();
    for (i, unit) in units.iter().enumerate() {
        let picture = decoder.decode(unit).unwrap();
        assert_eq!(picture.is_none(), (1..=15).contains(&i));
        pictures.extend(picture);
    }
    check_samples(
        pictures,
        &[31, 35, 33, 32, 34, 36],
        "e5778593f153e0629c4f5d8b9ef998da12a010009bbed32906671c5fc9a6e9ec",
    );
}

#[test]
fn gdr_decodes_hidden_references_but_never_fabricates_unavailable_samples() {
    // The original VTM pixels are unchanged, including the hidden prefix
    // the following P pictures use. Output suppression is tested separately.
    for count in [0, 1, 2] {
        check(
            &refresh::intra_gdr(count),
            &[0, 1, 2],
            "4c6b867b466d668946f6f3d57544be145afb9ea1c8596eed7d3e12b33b262c4a",
        );
    }
    let mut decoder = Decoder::default();
    let missing = assemble(&refresh::inter_gdr());
    assert!(missing[0].is_decoding_refresh());
    assert!(!missing[0].can_start_stream());
    assert!(matches!(
        decoder.decode(&missing[0]),
        Err(DecodeError::Unsupported("generated reference samples"))
    ));
    let units = assemble(VTM);
    assert!(matches!(
        decoder.decode(&units[1]),
        Err(DecodeError::MissingReference)
    ));
    assert_eq!(decoder.decode(&units[0]).unwrap().unwrap().poc(), 0);
}

#[test]
fn vvenc_native_planes_match_ffmpeg_across_coding_tools() {
    // VVenC 1.14.0 --preset faster -q 29 -r 24, synthetic samples.
    // FFmpeg rawvideo hashes, sorted by POC within each coded sequence,
    // cropped and without stride padding. The all-IDR stream starts a
    // new sequence on every frame and therefore keeps transmission order.
    for (data, count, depth, chroma, expected) in [
        (
            include_bytes!("vvenc-all-intra.vvc").as_slice(),
            12,
            8,
            VvcChromaFormat::Yuv420,
            "4fbd9c4f5d513504313d6d1043dee6bf98ce0925d923b15cb0861a6ed35e18ec",
        ),
        (
            include_bytes!("vvenc-gray.vvc").as_slice(),
            1,
            10,
            VvcChromaFormat::Monochrome,
            "88b3749f6ff24200fbf69609601b7c75aef033bdb605b0eddd3fcabca2a9936d",
        ),
        (
            include_bytes!("vvenc-hdr.vvc").as_slice(),
            5,
            10,
            VvcChromaFormat::Yuv420,
            "bea24df31e059592f9c45db6440bed6eb28a01a071c398cc803ba309b7b94ad5",
        ),
        (
            include_bytes!("vvenc-tiles.vvc").as_slice(),
            3,
            10,
            VvcChromaFormat::Yuv420,
            "f813d838d9ee5ce7deef47d45eb11ad968fb5549acd51fb1c5554b89ced6319f",
        ),
        (
            include_bytes!("vvenc-wpp.vvc").as_slice(),
            3,
            10,
            VvcChromaFormat::Yuv420,
            "5563f6bb28e770b949c1fd01776ea095afbe04437bd73f29de80a60fd3a2a258",
        ),
    ] {
        let mut decoder = Decoder::default();
        let mut pictures: Vec<_> = assemble(data)
            .iter()
            .map(|au| decoder.decode(au).unwrap().expect("coded picture"))
            .collect();
        assert_eq!(pictures.len(), count);
        pictures.sort_by_key(Picture::poc);
        let mut hash = Sha256::new();
        for pic in pictures {
            assert_eq!(pic.bit_depth(), depth);
            assert_eq!(pic.chroma_format(), chroma);
            let channels = if chroma == VvcChromaFormat::Monochrome {
                1
            } else {
                3
            };
            for plane in 0..channels {
                for row in pic.rows(plane) {
                    for value in row {
                        hash.update(&value.to_le_bytes()[..usize::from(depth.div_ceil(8))]);
                    }
                }
            }
        }
        assert_eq!(format!("{:x}", hash.finalize()), expected);
    }
}

#[test]
fn seek_seeds_the_selected_parameters_and_gaps_invalidate_references() {
    let units = assemble(VTM);
    let mut decoder = Decoder::default();
    let idr = &units[0];
    let no_sets = VvcAccessUnit::try_new(
        Some(idr.config().clone()),
        idr.units()
            .iter()
            .filter(|(n, _)| !n.header().nal_unit_type.is_parameter_set())
            .map(|(n, _)| n.clone())
            .collect(),
    )
    .unwrap();
    assert_eq!(decoder.decode(&no_sets).unwrap().unwrap().poc(), 0);
    // Identical parameters on another branch cannot stand in for a decoded predecessor.
    assert!(matches!(
        decoder.decode(&units[1]),
        Err(DecodeError::MissingReference)
    ));
    decoder.decode(idr).unwrap().expect("IDR");
    assert!(matches!(
        decoder.decode(&units[2]),
        Err(DecodeError::MissingReference)
    ));
    assert!(matches!(
        decoder.decode(&units[1]),
        Err(DecodeError::MissingReference)
    ));
    for unit in &units {
        decoder.decode(unit).unwrap().expect("coded picture");
    }
    decoder.reset();
    assert!(matches!(
        decoder.decode(&units[2]),
        Err(DecodeError::MissingReference)
    ));
}
