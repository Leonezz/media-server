use super::{DecodeError, DecodeSupport, Decoder, HashCheck, HashMethod, VvcOutputOrder, assemble};
use codec_vvc::{
    VvcNaluType,
    access::{VvcPictureHeader, VvcPictureParameters, VvcSliceContext, VvcSliceHeader},
};
use sha2::{Digest, Sha256};
use wire_codec::{BitHit, WireInspectWith};

// VTM 24.0 encoder_lowdelay_P_vtm.cfg, 128x128 4:2:0 synthetic moving
// checkerboard and chroma ramps, 30 Hz, QP 29, three pictures. CTUSize
// and MaxBTNonISlice=64, WaveFrontSynchro=EntryPointsPresent=1,
// DeblockingFilterOffsetInPPS=0, SEIDecodedPictureHash=1. Disable SAO,
// ALF, CCALF, LMCS, BDPCM, TS, SBT, MTS, RPR, TMVP and affine motion.
// Signal [-2, 0] on each plane. Use a disabled PPS and remove the
// inferred zero disabled bit in the SH, separate PH, then SH respectively.
const WPP: &[u8] = include_bytes!("../vtm-dbf-wpp.vvc");
// Same encoder, JointCbCr=0, SliceLevelDblk=0. The unmodified VTM PH
// now signals only the two luma offsets with the PPS filter enabled.
const LUMA: &[u8] = include_bytes!("../vtm-dbf-luma.vvc");

pub(super) fn verify(bytes: &[u8], dph: bool, expected: &str) {
    let units = assemble(bytes);
    assert_eq!(units.len(), 3);
    let mut order = VvcOutputOrder::default();
    let mut support = DecodeSupport::default();
    for au in &units {
        support
            .advance(au, &order.observe(au, ()).unwrap())
            .unwrap();
    }
    for mut decoder in [Decoder::default(), Decoder::with_block_maps(256 * 1024)] {
        let mut sum = Sha256::new();
        for (i, au) in units.iter().enumerate() {
            let pic = decoder.decode(au).unwrap().unwrap();
            assert_eq!(pic.poc(), i as i32);
            assert!(pic.hash_checks().eq(dph.then_some(HashCheck::Compared {
                method: HashMethod::Md5,
                y: true,
                chroma: Some([true, true]),
            })));
            for channel in 0..3 {
                for &sample in pic.rows(channel).flatten() {
                    sum.update(sample.to_le_bytes());
                }
            }
        }
        // VTM 24.0 DecoderApp native yuv420p10le, all three pictures.
        assert_eq!(format!("{:x}", sum.finalize()), expected);
    }
}

#[test]
fn a_disabled_pps_can_be_overridden_at_either_site_before_wpp_entries() {
    let expected = "1818c8e5897f546505872559104ad5c2ef9a163760a6169753c08841723147a7";
    verify(WPP, true, expected);
    // Corresponding VTM slices with embedded PHs, sharing the exact
    // same CABAC bytes, entry offsets and DPHs. Keep this placement
    // for the entire CLVS as required by §7.4.8.
    let embedded = [
        &WPP[..132],
        &WPP[140..146],
        &[0xc4, 0, 0x0d, 0x96, 0x59, 0x71, 0x90, 0x9d],
        &WPP[153..4428],
        &WPP[4458..4464],
        &[0x94, 4, 0x15, 2, 0x4b, 0x2c, 0xb9, 0xb3, 0x80],
        &WPP[4468..4627],
        &WPP[4653..4659],
        &[0x94, 8, 0x15, 0x2a, 0x96, 0x59, 0x71, 0x13, 0xf0],
        &WPP[4666..],
    ]
    .concat();
    verify(&embedded, true, expected);
}

#[test]
fn ph_chroma_inherits_luma_and_an_override_cannot_persist_across_pictures() {
    verify(
        LUMA,
        true,
        "31800a28e2fa5bfca9e8e6dbb06fa8142f4e7fb7ece580935276983b70a0f592",
    );
    // Same coded data, one disabled PPS. Override in pictures 0 and
    // 2 only. Filtering must stay disabled in the middle reference
    // picture even though its PPS was not retransmitted. Omit stale DPHs.
    let cycle = [
        &LUMA[..131],
        &[0x0f, 1, 0, 0, 0, 1, 0, 0x99, 0x88, 2, 0x5c, 0],
        &LUMA[142..4381],
        &[0, 0, 0, 1, 0, 0x99, 0x28, 8, 0x40, 0],
        &LUMA[4449..4561],
        &[0, 0, 0, 1, 0, 0x99, 0x28, 0x10, 0x97, 0],
        &LUMA[4629..4983],
    ]
    .concat();
    verify(
        &cycle,
        false,
        "085aa81db134d5313615c9b0e5f3100ba5967993dd51bfd69a27eebdeea41f9d",
    );
}

fn slice_tree(au: &super::VvcAccessUnit) -> wire_codec::SyntaxTree {
    let (nal, _) = au
        .units()
        .iter()
        .find(|(n, _)| n.header().nal_unit_type.is_vcl())
        .unwrap();
    let report = VvcSliceHeader::inspect_bytes_with(
        nal.payload().clone(),
        VvcSliceContext {
            config: au.config(),
            kind: nal.header().nal_unit_type,
            temporal_id: nal.header().temporal_id(),
            picture_header: Some(au.picture_header()),
        },
    );
    assert_eq!(&report.parsed.unwrap(), &au.slices()[0]);
    report.tree
}

#[test]
fn sh_escapes_before_entry_offsets_and_a_terminal_zero_word_preserve_both_subsets() {
    // Enable the SH extension, insert seven zero bytes, then append
    // a cabac_zero_word after the last subset. VTM verifies the same DPH.
    let input = [
        &WPP[..131],
        &[0xea],
        &WPP[132..146],
        &[
            6, 0xcb, 0x2c, 0xb8, 0x80, 0, 0, 3, 0, 0, 3, 0, 0, 3, 1, 0x90, 0x9d,
        ],
        &WPP[153..4369],
        &[0, 0, 3],
        &WPP[4369..4428],
    ]
    .concat();
    let units = assemble(&input);
    let au = &units[0];
    let tree = slice_tree(au);
    let offset = tree
        .find_by_path("ebsp.rbsp.slice_controls.entry[0].sh_entry_point_offset_minus1")
        .unwrap();
    assert_eq!(
        (offset.span.start.to_wire_bits(), offset.span.effective_bits),
        (123, 12)
    );
    assert_eq!(tree.node_at_bit(offset.span.start), BitHit::Node(offset.id));
    assert_eq!(au.slices()[0].controls.sh_entry_point_offset_minus1, [2126]);
    for mut decoder in [Decoder::default(), Decoder::with_block_maps(256 * 1024)] {
        let picture = decoder.decode(au).unwrap().unwrap();
        assert_eq!(
            super::native_sha256(&picture),
            "5611b8d26ab9a49384e842902eded0069683c929bee90ce68b9135f055cf670a"
        );
    }
}

#[test]
fn inferred_filter_switches_never_consume_wire_bits() {
    for (i, au) in assemble(WPP).iter().enumerate() {
        let pps = au.config().pps();
        let report =
            VvcPictureParameters::inspect_bytes_with(pps.payload().clone(), au.config().sequence());
        assert_eq!(&report.parsed.unwrap(), au.config().picture());
        assert_eq!(
            au.config().picture().pps_deblocking_filter_disabled_flag,
            Some(true)
        );
        let slice = &au.slices()[0];
        assert_eq!(
            slice.controls.sh_entry_point_offset_minus1,
            [[2126], [51], [159]][i]
        );
        let (tree, path, bit) = if i == 1 {
            let ph = au
                .units()
                .iter()
                .find(|(n, _)| n.header().nal_unit_type == VvcNaluType::PhNut)
                .unwrap();
            let report = VvcPictureHeader::inspect_bytes_with(ph.0.payload().clone(), au.config());
            assert_eq!(&report.parsed.unwrap(), au.picture_header());
            (report.tree, "rbsp.ph", 18)
        } else {
            (
                slice_tree(au),
                "ebsp.rbsp.slice_controls.sh",
                if i == 0 { 10 } else { 16 },
            )
        };
        assert!(
            tree.find_by_path(&format!("{path}_deblocking_filter_disabled_flag"))
                .is_none()
        );
        let beta = tree
            .find_by_path(&format!("{path}_luma_beta_offset_div2"))
            .unwrap();
        assert_eq!(
            (beta.span.start.to_wire_bits(), beta.span.effective_bits),
            (bit, 5)
        );
        assert_eq!(tree.node_at_bit(beta.span.start), BitHit::Node(beta.id));
    }
}

#[test]
fn supported_slice_overrides_still_require_complete_cabac_in_both_paths() {
    // Two CTU rows split into two slices of one tile. The second
    // either leaves the filter disabled or signals a different beta.
    // Header-only VTM variants with intentionally short coded payloads.
    for second in [&[0x43, 0x58][..], &[0x43, 0x64, 0x96, 0x5e]] {
        let stream = [
            &WPP[..115],
            &[
                0, 0, 0, 1, 0, 0x81, 0, 0, 0x20, 0x40, 0x40, 0x81, 0xd2, 0x25, 0xc8, 0x40, 8, 0x3d,
                0x9c, 2,
            ],
            &WPP[132..146],
            &[3, 0x65, 0x96, 0x5e, 0xab, 0x80, 0, 0, 0, 1, 0, 0x41],
            second,
            &[0xcd, 0x80],
        ]
        .concat();
        let units = assemble(&stream);
        assert_eq!(units[0].slices().len(), 2);
        let au = &units[0];
        let batch = VvcOutputOrder::default().observe(au, ()).unwrap();
        DecodeSupport::default().advance(au, &batch).unwrap();
        for mut decoder in [Decoder::default(), Decoder::with_block_maps(256 * 1024)] {
            let Err(DecodeError::Backend(error)) = decoder.decode(au) else {
                panic!("expected truncated slice data");
            };
            assert_eq!(
                error.to_string(),
                "VVC slice 0, CABAC subset 0 at slice data RBSP byte 0, local CTU row 0"
            );
            assert!(matches!(
                error.source().unwrap().downcast_ref::<DecodeError>(),
                Some(DecodeError::Backend(_))
            ));
        }
    }
}
