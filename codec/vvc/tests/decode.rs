#![cfg(feature = "decode")]

use bytes::Bytes;
use codec_vvc::{
    VvcAccessUnit, VvcAccessUnitAssembler, VvcAnnexB, VvcChromaFormat, VvcCodecError,
    decode::{DecodeError, DecodeSupport, Decoder, HashCheck, HashMethod, Picture},
    output::{VvcOutputOrder, VvcPictureOutput, VvcReferenceSource, VvcReferenceTarget},
};
use sha2::{Digest, Sha256};
use wire_codec::WireDecode;

#[path = "decode/blocks.rs"]
mod blocks;
#[path = "support/refresh.rs"]
mod refresh;
#[path = "support/rpr.rs"]
mod rpr;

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

    // Compare every sample, including chroma, in POC order with the
    // independent FFmpeg or VTM reconstruction (yuv420p10le).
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
fn gdr_generates_short_term_samples_only_on_a_valid_recovery_path() {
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
    let units = assemble(&refresh::inter_gdr());
    assert!(units[0].is_decoding_refresh());
    assert!(!units[0].can_start_stream());
    assert_eq!(decoder.decode(&units[0]).unwrap().unwrap().poc(), 1);
    let mut batch = VvcOutputOrder::default().observe(&units[0], ()).unwrap();
    assert_eq!(
        batch.references[0].lists[0][0].source,
        VvcReferenceSource::Generated { poc: 0 }
    );
    let check = |batch: &_| DecodeSupport::default().advance(&units[0], batch);
    check(&batch).unwrap();
    batch.output = VvcPictureOutput::Immediate;
    assert!(matches!(check(&batch), Err(DecodeError::MissingReference)));
    batch.output = VvcPictureOutput::Hidden;
    batch.references[0].lists[0][0].source = VvcReferenceSource::Missing;
    assert!(matches!(check(&batch), Err(DecodeError::MissingReference)));
    batch.references[0].lists[0][0].source = VvcReferenceSource::Generated { poc: 0 };
    batch.references[0].lists[0][0]
        .scale
        .as_mut()
        .unwrap()
        .constraints_active = true;
    assert!(matches!(
        check(&batch),
        Err(DecodeError::Unsupported("reference picture resampling"))
    ));
    batch.references[0].lists[0][0]
        .scale
        .as_mut()
        .unwrap()
        .constraints_active = false;
    batch.references[0].lists[0][0].target = VvcReferenceTarget::LongTerm(0);
    assert!(matches!(
        check(&batch),
        Err(DecodeError::Unsupported(
            "GDR long-term reference prediction"
        ))
    ));
    let units = assemble(VTM);
    assert!(matches!(
        decoder.decode(&units[1]),
        Err(DecodeError::MissingReference)
    ));
    assert_eq!(decoder.decode(&units[0]).unwrap().unwrap().poc(), 0);
}

// VTM 24.0, 12 synthetic 128x96 4:2:0 checkerboards, low-delay P and B,
// QP 37, GdrEnabled=1, GdrPocStart=5, GdrInterval=5, GdrPeriod=30.
// Retain the active SPS/PPS/APS
// and start at the GDR. References 4..1 are outside the cold bitstream.
const GDR_P: &[u8] = include_bytes!("vtm-gdr-p.vvc");
const GDR_B: &[u8] = include_bytes!("vtm-gdr-b.vvc");
const GDR_P_SUM: &str = "818eda1475a75efa24d05ee0762eeb1711ecb1aad531d12002f64b23fbe7b33a";
const GDR_B_SUM: &str = "e24f404da0abf403a77526211fcae9c0fe61ed1d8f571afb7e7a05ccd84b0051";
const GDR_POC: &[i32] = &[5, 6, 7, 8, 9, 10, 11];

#[test]
fn real_references_still_use_the_cold_gdr_walker_after_recovery() {
    // VTM 24.0 POC 11, full native yuv420p10le planes with TMVP off.
    for (pps, expected) in [
        (
            None,
            Some("f2023c8713c89d968f71f2b9be0e34d15d8d84bf55b8b32560c05d9dabbadff2"),
        ),
        (
            Some(rpr::SHIFTED),
            Some("5ad0db0d3314561cc9e5a44ffe8fe5e523d7957da766eba9964857bda3edf365"),
        ),
        (
            Some(rpr::VERTICAL),
            Some("ec73f77136ab850a6221f057d0f9bd0ba71bbd74fa70d78d24ad57149ec0522d"),
        ),
        (
            Some(rpr::BOTH),
            Some("2909026620078dce9f232ab21da69ddfb7f0e367b8ef1bfefed7f2bcfa5636bb"),
        ),
        (Some(rpr::SCALED), None),
        (Some(rpr::REVERSE), None),
    ] {
        let mut order = VvcOutputOrder::default();
        let mut support = DecodeSupport::default();
        let mut plain = Decoder::default();
        let mut observed = Decoder::with_block_maps(128 * 1024);
        for au in assemble(&rpr::gdr(pps)) {
            let batch = order.observe(&au, ()).unwrap();
            if batch.poc == 11 && pps == Some(rpr::SHIFTED) {
                let mut oversize = batch.clone();
                for entry in &mut oversize.references[0].lists[0] {
                    entry.scale.as_mut().unwrap().translation = Some([i32::MIN, 0]);
                }
                let mut probe = support;
                assert!(matches!(
                    probe.advance(&au, &oversize),
                    Err(DecodeError::Limit)
                ));
            }
            let eligibility = support.advance(&au, &batch);
            let a = plain.decode(&au);
            let b = observed.decode(&au);
            if batch.poc == 11 && expected.is_none() {
                assert!(batch.references[0].lists[0].iter().any(|r| {
                    r.active
                        && matches!(r.source, VvcReferenceSource::Picture { .. })
                        && r.scale.is_some_and(|s| s.constraints_active)
                }));
                assert!(matches!(
                    eligibility,
                    Err(DecodeError::Unsupported("reference picture resampling"))
                ));
                for result in [a, b] {
                    assert!(matches!(
                        result,
                        Err(DecodeError::Unsupported("reference picture resampling"))
                    ));
                }
                // A failed picture breaks subsequent replay, even for a
                // supported batch, until a fresh CLVSS is available.
                let mut normal = batch.clone();
                for entry in normal
                    .references
                    .iter_mut()
                    .flat_map(|s| s.lists.iter_mut().flatten())
                {
                    if let Some(scale) = &mut entry.scale {
                        scale.constraints_active = false;
                    }
                }
                assert!(matches!(
                    support.advance(&au, &normal),
                    Err(DecodeError::MissingReference)
                ));
                continue;
            }
            eligibility.unwrap();
            let a = a.unwrap().unwrap();
            let b = b.unwrap().unwrap();
            for c in 0..3 {
                assert!(a.rows(c).eq(b.rows(c)));
            }
            if batch.poc == 11 {
                assert_eq!(native_sha256(&a), expected.unwrap());
            }
        }
        let idr = &assemble(VTM)[0];
        let batch = VvcOutputOrder::default().observe(idr, ()).unwrap();
        support.advance(idr, &batch).unwrap();
        assert!(plain.decode(idr).unwrap().is_some());
        assert!(observed.decode(idr).unwrap().is_some());
    }
}

fn native_sha256(picture: &Picture) -> String {
    let mut sum = Sha256::new();
    for c in 0..3 {
        for &v in picture.rows(c).flatten() {
            sum.update(v.to_le_bytes());
        }
    }
    format!("{:x}", sum.finalize())
}

#[test]
fn translated_references_are_selected_before_the_first_observation_request() {
    use codec_vvc::decode::{BlockMapError, InterMotion, Translation};

    for pps in [rpr::SHIFTED, rpr::SCALED, rpr::REVERSE] {
        let pictures = assemble(&rpr::idr(pps));
        let [idr, inter] = &pictures[..] else {
            panic!()
        };
        let mut order = VvcOutputOrder::default();
        let mut support = DecodeSupport::default();
        support
            .advance(idr, &order.observe(idr, ()).unwrap())
            .unwrap();
        let available = support.advance(inter, &order.observe(inter, ()).unwrap());
        assert_eq!(available.is_ok(), pps == rpr::SHIFTED);
        for (mut decoder, map_error) in [
            (Decoder::default(), Some(BlockMapError::Disabled)),
            (
                Decoder::with_block_maps(0),
                Some(BlockMapError::BudgetExceeded),
            ),
            (Decoder::with_block_maps(128 * 1024), None),
        ] {
            decoder.decode_without_block_map(idr).unwrap().unwrap();
            let result = decoder.decode(inter);
            if pps == rpr::SHIFTED {
                // VTM 24.0, POC 1, yuv420p10le.
                let picture = result.unwrap().unwrap();
                assert_eq!(
                    native_sha256(&picture),
                    "8258f2af716ecd4e146ceebea394614c00c2d7a38007f46d4beccf10f829f9b6"
                );
                if let Some(error) = map_error {
                    assert_eq!(picture.block_map(), Err(error));
                } else {
                    // VTM D_BLOCK_STATISTICS_ALL. The window shift changes
                    // sample fetches, never the decoded MotionBufL0 value.
                    let first = picture.block_map().unwrap().at(0, 0).unwrap();
                    assert_eq!(
                        first.motion,
                        InterMotion::Translational([
                            Some(Translation {
                                ref_idx: 0,
                                reference: VvcReferenceSource::Picture { id: (), poc: 0 },
                                dx_16: 256,
                                dy_16: 0,
                            }),
                            None
                        ])
                    );
                }
            } else {
                assert!(matches!(
                    result,
                    Err(DecodeError::Unsupported("reference picture resampling"))
                ));
            }
        }
    }
}

#[test]
fn translated_views_preserve_the_dpb_and_original_picture_samples() {
    let frames = assemble(&rpr::following(Some(rpr::BOTH)));
    let mut decoder = Decoder::with_block_maps(128 * 1024);
    let mut pictures = Vec::new();
    for au in &frames {
        pictures.push(decoder.decode(au).unwrap().unwrap());
    }
    assert_eq!(pictures.len(), 8);
    // VTM 24.0. POC 12 needs a different translation for POC 11
    // than for the still-active pictures that preceded the first shift.
    assert_eq!(
        native_sha256(&pictures[7]),
        "e4b28dcd24aba5872d6a264c9554a7f62f84710e708d382a6938296cf63c2e50"
    );
    assert_eq!(
        native_sha256(&pictures[6]),
        "5ad0db0d3314561cc9e5a44ffe8fe5e523d7957da766eba9964857bda3edf365"
    );
    assert!(pictures[5].hash_checks().eq([HashCheck::Compared {
        method: HashMethod::Md5,
        y: true,
        chroma: Some([true, true]),
    }]));
    for (bytes, prof_disabled) in [
        (rpr::mixed_without_prof(), true),
        (rpr::following(None), false),
    ] {
        let frames = assemble(&bytes);
        let (last, prefix) = frames.split_last().unwrap();
        for au in prefix {
            decoder.decode_without_block_map(au).unwrap().unwrap();
        }
        assert_eq!(last.picture_header().ph_pic_order_cnt_lsb, 12);
        assert_eq!(
            last.picture_header().ph_prof_disabled_flag,
            Some(prof_disabled)
        );
        let result = decoder.decode(last);
        if prof_disabled {
            assert_eq!(
                native_sha256(&result.unwrap().unwrap()),
                "3bfaacfe156e3c3f979dc5183ef41ea08e92e4d76305f70f7c0129feeaa20eb2"
            );
        } else {
            assert!(matches!(
                result,
                Err(DecodeError::Unsupported("mixed or subpicture RPR"))
            ));
        }
    }
}

#[test]
fn cold_gdr_matches_vtm_including_all_four_hidden_pictures() {
    // VTM planes captured at the DPH check, before output suppression.
    // POCs 9..11 also have independent, in-band decoded-picture hashes.
    for (bytes, sum) in [(GDR_P, GDR_P_SUM), (GDR_B, GDR_B_SUM)] {
        let mut decoder = Decoder::default();
        let mut pictures = Vec::new();
        for unit in assemble(bytes) {
            let pic = decoder.decode(&unit).unwrap().unwrap();
            let expected = (pic.poc() >= 9).then_some(HashCheck::Compared {
                method: HashMethod::Md5,
                y: true,
                chroma: Some([true, true]),
            });
            assert!(pic.hash_checks().eq(expected));
            pictures.push(pic);
        }
        check_samples(pictures, GDR_POC, sum);
    }
}

#[test]
fn a_missing_recovering_picture_is_never_replaced_by_an_unavailable_reference() {
    let mut parser = VvcAccessUnitAssembler::default();
    let mut broken = Vec::new();
    for (i, unit) in assemble(GDR_P).into_iter().enumerate() {
        if i != 1 {
            for nal in unit.into_nals() {
                broken.extend(parser.push(nal, ()).unwrap());
            }
        }
    }
    broken.extend(parser.finish().unwrap());
    let mut decoder = Decoder::default();
    assert_eq!(decoder.decode(&broken[0]).unwrap().unwrap().poc(), 5);
    assert!(matches!(
        decoder.decode(&broken[1]),
        Err(DecodeError::Syntax(VvcCodecError::InvalidPicture {
            reason: "missing active reference picture"
        }))
    ));
    assert!(matches!(
        decoder.decode(&broken[2]),
        Err(DecodeError::MissingReference)
    ));
    // A fresh assembler's GDR must rebuild the unavailable slots from scratch.
    let mut pictures = Vec::new();
    for unit in assemble(GDR_P) {
        pictures.push(decoder.decode(&unit).unwrap().unwrap());
    }
    check_samples(pictures, GDR_POC, GDR_P_SUM);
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
