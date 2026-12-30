#![cfg(feature = "decode")]

use bytes::Bytes;
use codec_vvc::{
    VvcAccessUnit, VvcAccessUnitAssembler, VvcAnnexB, VvcChromaFormat, VvcCodecError,
    decode::{
        BlockMapError, DecodeError, DecodeSupport, Decoder, HashCheck, HashMethod, InterMotion,
        Picture, Translation,
    },
    output::{VvcOutputOrder, VvcPictureOutput, VvcReferenceSource, VvcReferenceTarget},
};
use sha2::{Digest, Sha256};
use wire_codec::WireDecode;

#[path = "decode/blocks.rs"]
mod blocks;
#[path = "support/rpr/ciip.rs"]
mod ciip;
#[path = "decode/deblocking.rs"]
mod deblocking;
#[path = "decode/layered.rs"]
mod layered;
#[path = "decode/long_term.rs"]
mod long_term;
#[path = "support/refresh.rs"]
mod refresh;
#[path = "support/rpr.rs"]
mod rpr;
#[path = "decode/slices.rs"]
mod slices;
#[path = "decode/subpictures.rs"]
mod subpictures;
#[path = "support/wpp.rs"]
mod wpp;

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

// DecoderApp output in POC order, one byte for 8-bit samples and
// little-endian u16 above 8 bits. Compare the per-plane DPH too.
fn reference_output(bytes: &[u8], count: usize, expected: &str) -> Vec<Picture> {
    let mut pictures = blocks::alongside(bytes, 512 * 1024);
    assert_eq!(pictures.len(), count);
    pictures.sort_by_key(Picture::poc);
    let mut sum = Sha256::new();
    for (poc, pic) in pictures.iter().enumerate() {
        assert_eq!(pic.poc(), poc as i32);
        assert_eq!(
            pic.hash_checks().collect::<Vec<_>>(),
            [HashCheck::Compared {
                method: HashMethod::Md5,
                y: true,
                chroma: Some([true, true]),
            }]
        );
        for component in 0..3 {
            for &value in pic.rows(component).flatten() {
                if pic.bit_depth() == 8 {
                    sum.update([u8::try_from(value).unwrap()]);
                } else {
                    sum.update(value.to_le_bytes());
                }
            }
        }
    }
    assert_eq!(format!("{:x}", sum.finalize()), expected);
    pictures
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
fn crei_checks_the_local_chroma_tree_without_requiring_a_block_map() {
    use codec_vvc::{VvcNaluType, access::VvcSliceType};

    // The SPS allows CCLM here, but this constrained stream never selects
    // it for the B slice.
    reference_output(
        include_bytes!("vtm-crei.vvc"),
        3,
        "fab86b96cb5c6b5bb3d74d721888af099c45fdd762ae6a46f5818cbdcd6c8fec",
    );

    // VTM 24.0, Main 10 4:2:0, intra period and GOP size 2. The middle
    // input has a 24x32 patch of 8x8 squares with matching chroma.
    // In both B RASLs the only LM_CHROMA_IDX covers three luma CUs
    // (4/8/4 x 32) in a separate 16x32 chroma leaf at (8,0) for 64x64
    // and (8,64) for 128x128 WPP. Stripes at top right give the first
    // WPP row 11 luma CUs, while the entire grey CRA has only four.
    for (source, kind, expected) in [
        (
            include_bytes!("vtm-crei-local-cclm.vvc").as_slice(),
            VvcSliceType::B,
            "74332129530ea1f3e8bf2e2a159e3b796b720b2db6d8d414e2ffbf4a65e257fb",
        ),
        (
            include_bytes!("vtm-crei-local-cclm-wpp.vvc").as_slice(),
            VvcSliceType::B,
            "0d5f3c457e66db1c30b583855aa76daf2e0e9e67a759b764e4b3815210bfd589",
        ),
        (
            include_bytes!("vtm-crei-rasl-i.vvc").as_slice(),
            VvcSliceType::I,
            "8a9a2eb09f55d8dafe0a454491320285bdfeb19227bdf785b60163b49a49caf5",
        ),
    ] {
        // Add only the indication, immediately before the first PH.
        let at = VvcAnnexB::decode_exact(Bytes::from_static(source))
            .unwrap()
            .units()
            .iter()
            .find(|n| n.nal.header().nal_unit_type == VvcNaluType::PhNut)
            .unwrap()
            .packet
            .start;
        let crei = [0, 0, 0, 1, 0, 0xb9, 207, 0, 0x80];
        let indicated = [&source[..at], &crei, &source[at..]].concat();
        let pictures = assemble(&indicated);
        let [idr, cra, rasl] = pictures.as_slice() else {
            panic!("expected IDR, CRA and RASL")
        };
        let [slice] = rasl.slices() else {
            panic!("expected one RASL slice")
        };
        assert_eq!(slice.nal_unit_type, VvcNaluType::RaslNut);
        assert_eq!(slice.slice_type(), kind);
        if kind == VvcSliceType::I {
            // D.10.2 permits all nine CCLM blocks in this RASL I slice.
            reference_output(&indicated, 3, expected);
            continue;
        }

        // Use the map size of the flat CRA (POC 2) for all pictures.
        // The RASL starts collecting and then runs out, before the
        // second CTU row in WPP. alongside returns decoding order.
        let reference = reference_output(source, 3, expected);
        let partial = reference[2].block_map().unwrap().retained_bytes();
        let bounded = blocks::alongside(source, partial);
        assert!(bounded[1].block_map().is_ok());
        assert_eq!(bounded[2].block_map(), Err(BlockMapError::BudgetExceeded));

        let entries = slice.controls.sh_entry_point_offset_minus1.len();
        for budget in [None, Some(0), Some(partial), Some(512 * 1024)] {
            let mut decoder = budget.map(Decoder::with_block_maps).unwrap_or_default();
            decoder.decode_without_block_map(idr).unwrap().unwrap();
            decoder.decode(cra).unwrap().unwrap();
            assert!(
                matches!(
                    decoder.decode(rasl),
                    Err(DecodeError::Syntax(VvcCodecError::InvalidPicture {
                        reason: "CCLM in a constrained RASL P or B slice"
                    }))
                ),
                "{entries} entry points, block map budget {budget:?}"
            );
            assert!(matches!(
                decoder.decode(rasl),
                Err(DecodeError::MissingReference)
            ));
            // Cold CRA skips the RASL. No CU syntax is available to validate.
            decoder.decode(cra).unwrap().unwrap();
            assert!(decoder.decode(rasl).unwrap().is_none());
        }
    }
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
    // The SPS and RPL specify a short-term reference. Even an unavailable
    // picture cannot be promoted by changing only the preflight binding.
    assert!(matches!(check(&batch), Err(DecodeError::MissingReference)));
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
            "f2023c8713c89d968f71f2b9be0e34d15d8d84bf55b8b32560c05d9dabbadff2",
        ),
        (
            Some(rpr::SHIFTED),
            "5ad0db0d3314561cc9e5a44ffe8fe5e523d7957da766eba9964857bda3edf365",
        ),
        (
            Some(rpr::VERTICAL),
            "ec73f77136ab850a6221f057d0f9bd0ba71bbd74fa70d78d24ad57149ec0522d",
        ),
        (
            Some(rpr::BOTH),
            "2909026620078dce9f232ab21da69ddfb7f0e367b8ef1bfefed7f2bcfa5636bb",
        ),
        (
            Some(rpr::SCALED),
            "8b75ac1eaefc62f3830c189d7f0b0e7075f4377c82c450f66777a6c8bab409c7",
        ),
        (
            Some(rpr::REVERSE),
            "bd4ace037b2fe7acbfc656909b11c4755f5da61377d7bdb6ad0ba6b605e4c040",
        ),
        (
            Some(rpr::REVERSE_BOTH),
            "522db740a156163185bfd9c6c98818b1cbab9b73fae53aa9a5f191dca1420568",
        ),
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
            support.advance(&au, &batch).unwrap();
            let a = plain.decode(&au).unwrap().unwrap();
            let b = observed.decode(&au).unwrap().unwrap();
            for c in 0..3 {
                assert!(a.rows(c).eq(b.rows(c)));
            }
            if batch.poc == 11 {
                assert_eq!(native_sha256(&a), expected);
                if pps == Some(rpr::SCALED) {
                    // VTM D_BLOCK_STATISTICS_ALL, IMVMode=3 with a
                    // non-unit ratio. Apply the primary luma filters.
                    assert_motion(&b, (56, 64), 1, 9, [-24, 0]);
                }
            }
        }
    }
}

#[test]
fn unsupported_resampling_invalidates_the_replay_until_a_fresh_clvss() {
    let mut order = VvcOutputOrder::default();
    let mut support = DecodeSupport::default();
    let mut decoders = [Decoder::default(), Decoder::with_block_maps(128 * 1024)];
    let units = assemble(&rpr::alf());
    let (last, prefix) = units.split_last().unwrap();
    for au in prefix {
        support
            .advance(au, &order.observe(au, ()).unwrap())
            .unwrap();
        for decoder in &mut decoders {
            decoder.decode(au).unwrap().unwrap();
        }
    }
    let batch = order.observe(last, ()).unwrap();
    assert_eq!(batch.poc, 9);
    assert_eq!(last.slices()[0].sh_alf_enabled_flag, Some(true));
    assert!(batch.references[0].lists[0].iter().any(|r| {
        r.active
            && matches!(r.source, VvcReferenceSource::Picture { .. })
            && r.scale.is_some_and(|s| s.constraints_active)
    }));
    assert!(matches!(
        support.advance(last, &batch),
        Err(DecodeError::Unsupported("reference picture resampling"))
    ));
    assert!(matches!(
        support.advance(last, &batch),
        Err(DecodeError::MissingReference)
    ));
    let idr = &assemble(VTM)[0];
    support
        .advance(idr, &VvcOutputOrder::default().observe(idr, ()).unwrap())
        .unwrap();
    for decoder in &mut decoders {
        assert!(matches!(
            decoder.decode(last),
            Err(DecodeError::Unsupported("reference picture resampling"))
        ));
        assert!(matches!(
            decoder.decode(last),
            Err(DecodeError::MissingReference)
        ));
        assert!(decoder.decode(idr).unwrap().is_some());
    }
}

#[test]
fn anisotropic_resampling_and_extreme_windows_match_vtm() {
    // Same coded dimensions, SPS max 256×128 with resolution changes allowed.
    // Replace the scaling window on POC 11. VTM 24.0, native yuv420p10le.
    let sps = [
        0x00, 0x79, 0x00, 0x0d, 0x02, 0x33, 0x80, 0x00, 0xe0, 0x10, 0x10, 0x10, 0x23, 0x50, 0x05,
        0xf4, 0x46, 0xe8, 0x84, 0x68, 0x85, 0x26, 0x46, 0x61, 0x36, 0x56, 0x30, 0x40, 0x82, 0x78,
        0x0a, 0x5f, 0xf5, 0xbf, 0x27, 0xe5, 0xd6, 0xb7, 0x1f, 0xda, 0xec, 0x62, 0x82,
    ];
    for (pps, expected) in [
        // [12,12,6,6]
        (
            &[
                0x00, 0x81, 0x00, 0x00, 0x20, 0x40, 0xc2, 0x86, 0x03, 0x03, 0x06, 0x29, 0x08, 0x00,
                0x81, 0xec, 0x85, 0x96, 0x58, 0x80,
            ][..],
            "1caa2ff301d6fb58ccd4876a40f32b9b2ecc0c30435dc2dd9ffc0a5516c63638",
        ),
        // [-224,-224,-168,-168]
        (
            &[
                0x00, 0x81, 0x00, 0x00, 0x20, 0x40, 0xc2, 0x80, 0x70, 0x40, 0x38, 0x20, 0x15, 0x10,
                0x0a, 0x8a, 0x90, 0x80, 0x08, 0x1e, 0xc8, 0x59, 0x65, 0x88,
            ][..],
            "46174c76d032f9048fecf0b5477554b7ff57388a23e3622c8590740b31b09d9a",
        ),
        // [-4,7,-2,4]
        (
            &[
                0x00, 0x81, 0x00, 0x00, 0x20, 0x40, 0xc2, 0x89, 0x1c, 0x51, 0x0a, 0x42, 0x00, 0x20,
                0x7b, 0x21, 0x65, 0x96, 0x20,
            ][..],
            "b4baedab77dd7ba9da5a2b873518abbff0e6e19e22eab84d0c234c9b4bd01878",
        ),
        // [10,10,-4,-4]
        (
            &[
                0x00, 0x81, 0x00, 0x00, 0x20, 0x40, 0xc2, 0x85, 0x02, 0x82, 0x44, 0xa9, 0x08, 0x00,
                0x81, 0xec, 0x85, 0x96, 0x58, 0x80,
            ][..],
            "7f2ac4ec42d6b4547472d74d758b14b516927907a99d3a763a63c56ff718eb1a",
        ),
    ] {
        let mut bytes = rpr::gdr(Some(pps));
        bytes[11..54].copy_from_slice(&sps);
        let mut decoder = Decoder::default();
        let mut last = None;
        for au in assemble(&bytes) {
            last = decoder.decode(&au).unwrap();
        }
        let last = last.unwrap();
        assert_eq!(last.poc(), 11);
        assert_eq!(native_sha256(&last), expected);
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

fn assert_motion(
    picture: &Picture,
    (x, y): (u32, u32),
    ref_idx: u8,
    poc: i32,
    [dx_16, dy_16]: [i32; 2],
) {
    let unit = picture.block_map().unwrap().at(x, y).unwrap();
    assert_eq!(
        unit.motion,
        InterMotion::Translational([
            Some(Translation {
                ref_idx,
                reference: VvcReferenceSource::Picture { id: (), poc },
                dx_16,
                dy_16,
            }),
            None
        ])
    );
}

#[test]
fn resampling_is_selected_before_the_first_observation_request() {
    // VTM 24.0, POC 1, yuv420p10le.
    for (pps, expected) in [
        (
            rpr::SHIFTED,
            "8258f2af716ecd4e146ceebea394614c00c2d7a38007f46d4beccf10f829f9b6",
        ),
        (
            rpr::SCALED,
            "438843c6e2dac85d766b0501326a05d89221d47c14d1ddb87f8850a1d55b3758",
        ),
        (
            rpr::REVERSE,
            "549c7f0aaa0fb7e7abe2d4d101562543552952c03d5378e722b37d3d2557e24d",
        ),
    ] {
        let pictures = assemble(&rpr::idr(pps));
        let [idr, inter] = &pictures[..] else {
            panic!()
        };
        let mut order = VvcOutputOrder::default();
        let mut support = DecodeSupport::default();
        support
            .advance(idr, &order.observe(idr, ()).unwrap())
            .unwrap();
        support
            .advance(inter, &order.observe(inter, ()).unwrap())
            .unwrap();
        for (mut decoder, map_error) in [
            (Decoder::default(), Some(BlockMapError::Disabled)),
            (
                Decoder::with_block_maps(0),
                Some(BlockMapError::BudgetExceeded),
            ),
            (Decoder::with_block_maps(128 * 1024), None),
        ] {
            decoder.decode_without_block_map(idr).unwrap().unwrap();
            let picture = decoder.decode(inter).unwrap().unwrap();
            assert_eq!(native_sha256(&picture), expected);
            if let Some(error) = map_error {
                assert_eq!(picture.block_map(), Err(error));
            } else {
                // Window changes affect sample fetches, never MotionBufL0.
                assert_motion(&picture, (0, 0), 0, 0, [256, 0]);
            }
        }
    }
}

#[test]
fn vtm_switches_resolution_and_uses_both_sizes_in_the_same_picture() {
    let units = assemble(rpr::RESOLUTION_SWITCH);
    assert_eq!(units.len(), 3);
    for (mut decoder, observe) in [
        (Decoder::default(), false),
        (Decoder::with_block_maps(128 * 1024), true),
    ] {
        let mut pictures = Vec::new();
        for (au, (size, expected)) in units.iter().zip([
            (
                (192, 128),
                "7d156b90f33117603b035fb6f863e571275b686a5ac85104cdcc57747250f69f",
            ),
            (
                (96, 64),
                "df2ae8ad3bd70248ac58fbdaeecdb73a70a91db8d846915801f4788ecf1c216a",
            ),
            (
                (192, 128),
                "85b6e4c3a29909817152a59949b7f5e7e53f6f9e92b9ec60e119200be8a40022",
            ),
        ]) {
            let pic = decoder.decode(au).unwrap().unwrap();
            assert_eq!(pic.poc(), pictures.len() as i32);
            assert_eq!(pic.size(), size);
            assert!(pic.hash_checks().eq([HashCheck::Compared {
                method: HashMethod::Md5,
                y: true,
                chroma: Some([true, true]),
            }]));
            assert_eq!(native_sha256(&pic), expected);
            pictures.push(pic);
        }
        if observe {
            // D_BLOCK_STATISTICS_ALL shows a half-sample vertical motion
            // on the smaller picture, then two different reference sizes.
            assert_motion(&pictures[1], (40, 24), 0, 0, [-16, 40]);
            assert_motion(&pictures[2], (96, 0), 0, 1, [304, 336]);
            assert_motion(&pictures[2], (32, 120), 1, 0, [112, 56]);
        }
    }
}

// VTM 24.0 low-delay P, four synthetic 128x96 pictures, QP 31,
// RPR switching order 0,2,0,0, ALF and CCALF off. POC 1 is cropped
// to 86x64. Both streams signal PROF, only the rotating texture uses it.
const RPR_PROF_P: &[u8] = include_bytes!("vtm-rpr-prof-p.vvc");
const RPR_PROF_AFFINE: &[u8] = include_bytes!("vtm-rpr-prof-affine.vvc");

#[test]
fn mixed_strps_preserve_the_selected_slots_when_prof_is_signalled() {
    let pictures = reference_output(
        RPR_PROF_P,
        4,
        "d574d3318e433af0609cbe00e22acf35ed49ee2f0925122af2574f5e63d5ff47",
    );
    // DecoderApp D_BLOCK_STATISTICS_ALL. The left side uses the native
    // ColPic. The right side uses the smaller picture. Both feed POC 3.
    assert_motion(&pictures[2], (0, 0), 1, 0, [-32, 32]);
    assert_motion(&pictures[2], (64, 0), 0, 1, [0, 0]);
    assert_motion(&pictures[3], (0, 0), 0, 2, [64, 0]);

    let mut order = VvcOutputOrder::default();
    let mut support = DecodeSupport::default();
    for (i, au) in assemble(RPR_PROF_P).iter().enumerate() {
        let batch = order.observe(au, i).unwrap();
        support.advance(au, &batch).unwrap();
        if i == 2 {
            let ph = au.picture_header();
            assert_eq!(
                au.config().sequence().sps_affine_prof_enabled_flag,
                Some(true)
            );
            assert_eq!(ph.ph_prof_disabled_flag, Some(false));
            assert_eq!(au.slices()[0].collocated_reference(ph), Some((0, 1)));
            for (slot, source, ratio) in [(0, 1, [11008, 10923]), (1, 0, [16384, 16384])] {
                let r = &batch.references[0].lists[0][slot];
                assert!(r.active);
                assert_eq!(
                    r.source,
                    VvcReferenceSource::Picture {
                        id: source,
                        poc: source as i32
                    }
                );
                let scale = r.scale.unwrap();
                assert_eq!([scale.x, scale.y], ratio);
            }
        }
    }
}

// Same VTM settings. MIXED swaps the textured and flat halves at POC 1.
// TEMPORAL repeats the first texture and switches sizes in order 2,0,0,0.
const RPR_AFFINE_MIXED: &[u8] = include_bytes!("vtm-rpr-affine-mixed.vvc");
const RPR_AFFINE_TEMPORAL: &[u8] = include_bytes!("vtm-rpr-affine-temporal.vvc");

#[test]
fn mixed_strps_refine_only_native_affine_blocks_in_the_selected_list() {
    let native = reference_output(
        RPR_PROF_AFFINE,
        4,
        "72956163f3450601723daca6fa4843f0d3e65d42b245647d8647f9bf0be89d9f",
    );
    let mixed = reference_output(
        RPR_AFFINE_MIXED,
        4,
        "0910d83ca68e7cf30d54060fc62c0351a75cd5c7e2f9e31682fbb7ebaca81f3f",
    );
    // DecoderApp spatial MvL0 in 1/16 luma units. POC 1 selects the
    // larger picture for six-parameter AMVP and inherited merge. At
    // POC 2, explicit and merged blocks use both slots, even inside
    // the same CTU. Only slot 1 (POC 0) is native there.
    for (picture, x, y, slot, poc, dx_16, dy_16) in [
        (&native[2], 0, 8, 1, 0, -24, -100),
        (&native[2], 28, 20, 1, 0, -8, -60),
        (&native[2], 0, 24, 1, 0, -40, -84),
        (&mixed[1], 64, 0, 0, 0, -912, 0),
        (&mixed[1], 80, 0, 0, 0, -916, 0),
        (&mixed[2], 0, 16, 1, 0, -28, -92),
        (&mixed[2], 0, 48, 1, 0, -60, -64),
        (&mixed[2], 64, 0, 0, 1, 48, -40),
        (&mixed[2], 92, 60, 0, 1, 20, 36),
        (&mixed[2], 104, 48, 0, 1, 40, 44),
    ] {
        let map = picture.block_map().unwrap();
        assert_eq!(map.at(x, y).unwrap().motion, InterMotion::Subblock);
        assert_eq!(
            map.subblock_at(x, y),
            Some([
                Some(Translation {
                    ref_idx: slot,
                    reference: VvcReferenceSource::Picture { id: (), poc },
                    dx_16,
                    dy_16,
                }),
                None
            ])
        );
    }
    assert_motion(&mixed[3], (0, 0), 0, 2, [40, 20]);
}

#[test]
fn mixed_strps_reject_temporal_subblock_merge_without_relying_on_picture_hashes() {
    let bad = blocks::without_suffix_sei_from(RPR_AFFINE_TEMPORAL, 0);
    let good = blocks::without_suffix_sei_from(RPR_AFFINE_MIXED, 0);
    for mut decoder in [Decoder::default(), Decoder::with_block_maps(128 * 1024)] {
        for au in &bad[..2] {
            decoder.decode(au).unwrap().unwrap();
        }
        // At (0,24), SbCol takes slot 0 before the inherited candidate
        // at index 1. Do not commit an approximation or its history.
        assert!(matches!(
            decoder.decode(&bad[2]),
            Err(DecodeError::Unsupported(
                "RPR P slice temporal subblock merge"
            ))
        ));
        assert!(matches!(
            decoder.decode(&bad[3]),
            Err(DecodeError::MissingReference)
        ));
        for au in &good[..3] {
            decoder.decode(au).unwrap().unwrap();
        }
        assert_eq!(
            native_sha256(&decoder.decode(&good[3]).unwrap().unwrap()),
            "7d86aa939ba07f3dc15c05b1c9c5c51f4a3903528e6e12c87f12d0ed14a1c62d"
        );
    }
}

// VTM 24.0 low-delay P, synthetic 128x96, QP 27, RPR order 0,2,0,0,
// ALF, CCALF, affine and SbTMVP off. POC 1 is cropped to 86x64.
const RPR_CIIP_P: &[u8] = include_bytes!("vtm-rpr-ciip-p.vvc");

#[test]
fn mixed_strps_combine_planar_with_the_selected_scaled_or_native_slot() {
    let pictures = reference_output(
        RPR_CIIP_P,
        4,
        "3791d46e7174a59c7d0ee5442fe5047e5df97cd7d96c1951598707c83bb29560",
    );
    // DecoderApp CiipFlag=1. On POC 2 merge indices 0 and 2 select
    // different reference sizes, both with residuals on all three planes.
    for (p, x, y, slot, source, mv) in [
        (1, 0, 0, 0, 0, [0, 0]),
        (2, 80, 0, 0, 1, [768, 832]),
        (2, 72, 16, 1, 0, [0, 0]),
    ] {
        let cu = pictures[p].block_map().unwrap().at(x, y).unwrap();
        assert!(cu.merge && !cu.skip);
        assert_eq!(cu.hpel_if_idx, None);
        assert_motion(&pictures[p], (x, y), slot, source, mv);
    }
    assert_motion(&pictures[3], (0, 0), 0, 2, [64, 0]);
}

#[test]
fn mixed_strps_weight_each_ciip_reference_before_planar_blending() {
    let data = ciip::weighted(ciip::WeightSlots::Selected);
    let pictures = reference_output(
        &data,
        4,
        "57b0865086fc9ee069cf4d5db1833d0c05f334ebd0e1c40595e256383119c6ab",
    );
    let aus = assemble(&data);
    let table = aus[2].slices()[0].controls.weights.as_ref().unwrap();
    assert_eq!(table.luma_log2_weight_denom, 3);
    assert_eq!(table.delta_chroma_log2_weight_denom, Some(1));
    assert_eq!(table.delta_luma_weight_l0, [Some(-1), Some(2)]);
    assert_eq!(table.luma_offset_l0, [Some(5), Some(-4)]);
    assert_eq!(table.delta_chroma_weight_l0, [Some([1, -1]), Some([-2, 1])]);
    assert_eq!(table.delta_chroma_offset_l0, [Some([-2, 3]), Some([5, -3])]);
    // DecoderApp after in-loop filtering. The scaled slot uses merge_idx
    // 0, the native slot uses merge_idx 2, and POC 3 consumes the result.
    for (x, y, slot, source, mv, values) in [
        (80, 0, 0, 1, [768, 832], [620, 490, 547]),
        (72, 16, 1, 0, [0, 0], [164, 461, 510]),
    ] {
        assert_motion(&pictures[2], (x, y), slot, source, mv);
        for (c, v) in values.into_iter().enumerate() {
            let shift = usize::from(c != 0);
            assert_eq!(
                pictures[2].rows(c).nth(y as usize >> shift).unwrap()[x as usize >> shift],
                v
            );
        }
    }
    assert_motion(&pictures[3], (0, 0), 0, 2, [64, 0]);
}

#[test]
fn mixed_strps_do_not_apply_weights_from_unused_active_slots() {
    let data = ciip::weighted(ciip::WeightSlots::Unused);
    let pictures = reference_output(
        &data,
        4,
        "3791d46e7174a59c7d0ee5442fe5047e5df97cd7d96c1951598707c83bb29560",
    );
    let aus = assemble(&data);
    let table = aus[3].slices()[0].controls.weights.as_ref().unwrap();
    assert_eq!(table.delta_luma_weight_l0, [None, Some(-1), Some(2)]);
    assert!(
        pictures[3]
            .block_map()
            .unwrap()
            .units()
            .iter()
            .all(|cu| matches!(
                cu.motion,
                InterMotion::Translational([Some(Translation { ref_idx: 0, .. }), None])
            ))
    );
}

#[test]
fn mixed_strps_with_ciip_and_one_ctu_row_ignore_wpp() {
    for (mut data, expected) in [
        (
            RPR_CIIP_P.to_vec(),
            "3791d46e7174a59c7d0ee5442fe5047e5df97cd7d96c1951598707c83bb29560",
        ),
        (
            ciip::weighted(ciip::WeightSlots::Selected),
            "57b0865086fc9ee069cf4d5db1833d0c05f334ebd0e1c40595e256383119c6ab",
        ),
    ] {
        // Re-encoding with --WaveFrontSynchro=1 changes only this SPS bit.
        data[16] ^= 0x08;
        reference_output(&data, 4, expected);
    }
}

// VTM 24 low-delay P, 64x64 CTUs, WPP, RPR order 0,2,0,0. The 128x144
// clip is EncoderApp output (QP 29). The 128x96 clip (QP 27) retains the
// original CABAC substreams, with explicit SH weights added to POC 2 and
// all decoded picture hashes recomputed using DecoderApp.
const RPR_CIIP_WPP: &[u8] = include_bytes!("vtm-rpr-ciip-wpp.vvc");
const RPR_CIIP_WPP_WEIGHTED: &[u8] = include_bytes!("vtm-rpr-ciip-wpp-weighted.vvc");

#[test]
fn mixed_strps_with_ciip_observe_the_wpp_column_boundary() {
    let weighted = reference_output(
        RPR_CIIP_WPP_WEIGHTED,
        4,
        "cc9a75d10be311fa9b7eec12a3d551358a2bd771a07911fd62e0753d59834bfa",
    );
    let plain = reference_output(
        RPR_CIIP_WPP,
        4,
        "19ea3833316143a2d819d5c52976b7f20a4385a4043bec845dfbb4baef8ccc03",
    );
    for (data, entries, weights) in [
        (RPR_CIIP_WPP_WEIGHTED, &[303][..], Some([Some(-1), Some(2)])),
        (RPR_CIIP_WPP, &[118, 98][..], None),
    ] {
        let aus = assemble(data);
        let sh = &aus[2].slices()[0];
        assert_eq!(sh.controls.sh_entry_point_offset_minus1, entries);
        assert_eq!(
            sh.collocated_reference(aus[2].picture_header()),
            Some((0, 1))
        );
        assert_eq!(
            aus[3].slices()[0].collocated_reference(aus[3].picture_header()),
            Some((0, 0))
        );
        assert_eq!(
            sh.controls
                .weights
                .as_ref()
                .map(|t| t.delta_luma_weight_l0.as_slice()),
            weights.as_ref().map(|w| w.as_slice())
        );
    }
    // At (48,64), the 16x8 CIIP CU must not read (64,63) in the next
    // CTU column. DecoderApp substitutes Y=679 for the unavailable Y=693.
    // In the three-row clip only the left intra neighbour differs between
    // the adjacent scaled and native blocks (Planar weights 3 and 2).
    for (pictures, x, y, slot, source, values) in [
        (&weighted, 48, 64, 1, 0, [163, 506, 542]),
        (&plain, 32, 72, 0, 1, [327, 428, 519]),
        (&plain, 48, 72, 1, 0, [188, 450, 531]),
    ] {
        assert_motion(&pictures[2], (x, y), slot, source, [0, 0]);
        for (c, v) in values.into_iter().enumerate() {
            let shift = usize::from(c != 0);
            assert_eq!(
                pictures[2].rows(c).nth(y as usize >> shift).unwrap()[x as usize >> shift],
                v
            );
        }
    }
    for pictures in [weighted, plain] {
        assert_motion(&pictures[3], (0, 0), 0, 2, [64, 0]);
    }
}

#[test]
fn mixed_strps_report_damaged_wpp_rows_and_recover_without_picture_hashes() {
    check_ciip_recovery(
        RPR_CIIP_WPP_WEIGHTED,
        958,
        "VVC CABAC subset 0 at slice data RBSP byte 0, local CTU row 0",
        "dde9d9edc6bb16a7bdafb2054726f6c87284e6ad973cd140ee326910d0fd9fdf",
    );
    check_ciip_recovery(
        RPR_CIIP_WPP,
        600,
        "VVC CABAC subset 1 at slice data RBSP byte 119, local CTU row 1",
        "8a7a63d2b78650d043c817a25e7945752d24ffa5cfc90f562c53c58a7d4bfb48",
    );
}

fn check_ciip_recovery(data: &[u8], end: usize, location: &str, expected: &str) {
    // Flip the final padding bit before the next row's entry point in POC 2.
    let mut damaged = data.to_vec();
    damaged[end] ^= 1;
    let bad = blocks::without_suffix_sei_from(&damaged, 0);
    let good = blocks::without_suffix_sei_from(data, 0);
    let mut decoder = Decoder::with_block_maps(128 * 1024);
    for au in &bad[..2] {
        decoder.decode(au).unwrap().unwrap();
    }
    let Err(DecodeError::Backend(error)) = decoder.decode(&bad[2]) else {
        panic!("missing WPP row error");
    };
    assert_eq!(error.to_string(), location);
    assert!(matches!(
        error.source().and_then(|e| e.downcast_ref::<DecodeError>()),
        Some(DecodeError::Syntax(VvcCodecError::InvalidField {
            field: "byte_alignment_bit_equal_to_zero",
            ..
        }))
    ));
    assert!(matches!(
        decoder.decode(&bad[3]),
        Err(DecodeError::MissingReference)
    ));
    for au in &good[..3] {
        decoder.decode_without_block_map(au).unwrap().unwrap();
    }
    assert_eq!(
        native_sha256(&decoder.decode(&good[3]).unwrap().unwrap()),
        expected
    );
}

#[test]
fn stream_preflight_checks_only_active_resampled_references() {
    let native = assemble(include_bytes!("vtm-cu-rows.vvc"));
    let mut order = VvcOutputOrder::default();
    let mut support = DecodeSupport::default();
    let first = &native[0];
    assert!(
        !first
            .config()
            .sequence()
            .prefix
            .sps_ref_pic_resampling_enabled_flag
    );
    support
        .advance(first, &order.observe(first, ()).unwrap())
        .unwrap();
    let current = &native[1];
    let mut batch = order.observe(current, ()).unwrap();
    let mut control = support;
    control.advance(current, &batch).unwrap();

    // Exercise the stream decoder's reference binding guard with an
    // independently resolved scale from the resolution-switch sequence.
    let scaled = assemble(rpr::ROWS);
    let mut scaled_order = VvcOutputOrder::default();
    scaled_order.observe(&scaled[0], ()).unwrap();
    let change = scaled_order.observe(&scaled[1], ()).unwrap();
    let mut inactive = batch.clone();
    let reference = &mut batch.references[0].lists[0][0];
    reference.scale = change.references[0].lists[0][0].scale;
    assert!(reference.active && reference.scale.unwrap().constraints_active);
    // Add an inactive tail entry, leaving the signalled active prefix intact.
    let mut tail = *reference;
    tail.active = false;
    inactive.references[0].lists[0].push(tail);
    let mut control = support;
    control.advance(current, &inactive).unwrap();

    // Flipping an active slot's flag cannot hide the resampling requirement.
    let mut missing = batch.clone();
    missing.references[0].lists[0][0].active = false;
    let mut control = support;
    assert!(matches!(
        control.advance(current, &missing),
        Err(DecodeError::MissingReference)
    ));
    assert!(matches!(
        support.advance(current, &batch),
        Err(DecodeError::Unsupported(
            "stream reference picture resampling"
        ))
    ));
    assert!(matches!(
        support.advance(current, &inactive),
        Err(DecodeError::MissingReference)
    ));
}

#[test]
fn single_column_resampling_preserves_all_rows_and_references() {
    // D_BLOCK_STATISTICS_ALL for the dual-tree IDR and both P pictures,
    // including fractional L0 MVs and references to the previous picture
    // and the IDR.
    for (bytes, intra, counts, trace) in [
        (
            rpr::WPP,
            "8f19d1792a344db32c7a0142ee628715b8a2e296e227cb70ade8ce1110eae224",
            [516, 5, 24],
            "e79bd8064adf31de4377e183898c1b9e7dc9a37b0e0e40415dea067a5bd67563",
        ),
        (
            rpr::SAO,
            "e3b0ad5d5fc2be69ee544060aa3025cd691b47b57c4f8e2f56352a529beb0ba1",
            [742, 5, 29],
            "73c890e02102691899b31d030b7af15788471d08690295746548cb2d7e3fc632",
        ),
    ] {
        let mut order = VvcOutputOrder::default();
        let mut support = DecodeSupport::default();
        let pictures = blocks::alongside(bytes, 128 * 1024);
        assert_eq!(pictures.len(), 3);
        assert_eq!(blocks::trace_digest(&pictures[..1], true), intra);
        assert_eq!(blocks::trace_digest(&pictures[1..], true), trace);
        for (i, (au, pic)) in assemble(bytes).iter().zip(&pictures).enumerate() {
            support
                .advance(au, &order.observe(au, ()).unwrap())
                .unwrap();
            let entries = &au.slices()[0].controls.sh_entry_point_offset_minus1;
            assert_eq!(entries.len(), usize::from(bytes == rpr::WPP && i != 1));
            assert!(pic.hash_checks().eq([HashCheck::Compared {
                method: HashMethod::Md5,
                y: true,
                chroma: Some([true, true]),
            }]));
            assert_eq!(pic.block_map().unwrap().units().len(), counts[i]);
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
fn monochrome_and_high_depth_predictions_keep_component_hashes_independent() {
    // VTM 24.0 high-bit-depth build, 64x64 IDR/P/P, QP 30. DecoderApp
    // reconstructions widened to little-endian u16, with no row padding.
    for (data, depth, format, offset, hashes) in [
        (
            include_bytes!("vtm-mono8-p.vvc").as_slice(),
            8,
            VvcChromaFormat::Monochrome,
            286,
            [
                "e7abcc5225d73694eab5a54815990ad4d57a6b73373b415b838ebc39096b5df5",
                "d7383d447db03f84204ec688cf7ab8d7ab7cbe507852005f719959bcd560964c",
                "be6cbdd05235a329ebeec0d4b47427b3771d82af22640489e0107aea92870faf",
            ],
        ),
        (
            include_bytes!("vtm-420-12bit-p.vvc").as_slice(),
            12,
            VvcChromaFormat::Yuv420,
            412,
            [
                "5c84274dc4a39571a9e7ddd59387aefa1fb197d03561c353023923508f0996b0",
                "ba1253f1b49a77bb4211adc2bfae9edb7cbecfc29c41743b229db13501952296",
                "dd4c5a382a3478e8fa266100ebddac6c60a35bc2df70676926fdc9f8ca776358",
            ],
        ),
    ] {
        // Flip the first byte of the POC 1 decoded picture hash (Y for
        // monochrome, Cb for 4:2:0). POC 2 must still use the same samples.
        let mut damaged = data.to_vec();
        damaged[offset] ^= 1;
        let mut decoder = Decoder::with_block_maps(0);
        let original = blocks::alongside(data, 256 * 1024);
        assert_eq!(original.len(), hashes.len());
        let units = assemble(&damaged);
        assert_eq!(units.len(), original.len());
        let colour = format != VvcChromaFormat::Monochrome;
        for (poc, ((pic, au), expected)) in original.iter().zip(units).zip(hashes).enumerate() {
            assert_eq!(pic.poc(), poc as i32);
            assert_eq!(pic.size(), (64, 64));
            assert_eq!(pic.bit_depth(), depth);
            assert_eq!(pic.chroma_format(), format);
            assert_eq!(native_sha256(pic), expected);
            assert!(pic.hash_checks().eq([HashCheck::Compared {
                method: HashMethod::Md5,
                y: true,
                chroma: colour.then_some([true, true]),
            }]));
            let other = decoder.decode(&au).unwrap().unwrap();
            assert_eq!(native_sha256(&other), expected);
            assert!(other.hash_checks().eq([HashCheck::Compared {
                method: HashMethod::Md5,
                y: colour || poc != 1,
                chroma: colour.then_some([poc != 1, true]),
            }]));
        }
    }
}

#[test]
fn vvenc_native_planes_match_ffmpeg_across_coding_tools() {
    let wpp = wpp::compliant_wpp();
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
            wpp.as_slice(),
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
