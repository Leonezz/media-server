use super::{
    BlockMapError, DecodeError, DecodeSupport, Decoder, HashCheck, HashMethod, VvcAccessUnit,
    VvcOutputOrder, assemble,
    blocks::{alongside, check_rows, trace_digest, without_suffix_sei_from},
    deblocking::verify,
};
use codec_vvc::{access::VvcPictureParameters, decode::CodingUnit};
use sha2::{Digest, Sha256};
use wire_codec::{BitHit, WireInspectWith};

#[path = "slices/wpp.rs"]
mod wpp;

// Same synthetic source, low-delay settings and DPH as vtm-dbf-wpp.
// VTM 24.0 EnablePicPartitioning=1, EnablePictureHeaderInSliceHeader=0.
// ROWS splits one tile horizontally, RectSlicePositions="0 1 2 3".
// COLUMNS uses a tile per slice, RectSlicePositions="0 2 1 3", WPP
// and SH overrides of a disabled PPS. FOUR uses a tile per CTU with
// RectSlicePositions="0 0 2 2 1 1 3 3". Only COLUMNS uses WPP.
const ROWS: &[u8] = include_bytes!("../vtm-two-slices.vvc");
const COLUMNS: &[u8] = include_bytes!("../vtm-tiled-wpp.vvc");
const FOUR: &[u8] = include_bytes!("../vtm-four-slices.vvc");
const COLUMNS_HASH: &str = "3da3d55854c4dcc3deadbc4cb2fb8eca909b034b1f6130aa152139514e47e722";
const ROWS_HASH: &str = "9c389c4dc50be259c973fb3cbb8c8fd04efe2569a44d44f7f52b21f0e3d67052";

// VTM 24.0, DualITree=0, DisableLoopFilterAcrossSlices=1 and TMVP.
// GRID and EDGES use five frames of a translating synthetic gradient
// and disc with encoder_lowdelay_vtm.cfg, QP=30 and CTUSize=64.
// GRID uses FOUR's non-raster layout and SAO. EDGES uses a 120x120
// input split vertically across two CTU rows, without SAO or WPP.
// MIXED uses ROWS's layout with TMVP. The top strip uses QP=29 and
// SAO, the bottom uses QP=31 without SAO. Preserve the latter's QpY
// by adding 2 to sh_qp_delta relative to the shared PPS. Disable DBF
// on the bottom P slices. VTM decoded the combined stream from IDR.
const GRID: &[u8] = include_bytes!("../vtm-slice-grid.vvc");
const EDGES: &[u8] = include_bytes!("../vtm-slice-edges.vvc");
const MIXED: &[u8] = include_bytes!("../vtm-slice-qp.vvc");

// The same sources as GRID and EDGES, now in a single rectangular
// slice. DisableLoopFilterAcrossTiles=1. TILE_B uses four one-CTU
// tiles with WPP, SAO and entry point offsets. TILE_P uses two
// two-row tiles with encoder_lowdelay_P_vtm.cfg, no WPP, SAO or
// entry offsets. Both retain deblocking, TMVP and the VTM DPH.
const TILE_B: &[u8] = include_bytes!("../vtm-tile-b.vvc");
const TILE_P: &[u8] = include_bytes!("../vtm-tile-p.vvc");

#[test]
fn independent_slices_apply_their_own_sao_and_deblocking_before_tmvp() {
    verify(
        MIXED,
        false,
        "7fbc24989d65aa61e88a5ae8cf54bcb4221663fda80d7c411b3c5394c262f794",
    );
    for (i, au) in assemble(MIXED).iter().enumerate() {
        let [a, b] = au.slices() else {
            panic!("expected two strips")
        };
        assert_eq!(a.controls.sh_sao_luma_used_flag, Some(true));
        assert_eq!(b.controls.sh_sao_luma_used_flag, Some(false));
        assert_eq!(a.controls.sh_deblocking_filter_disabled_flag, Some(false));
        assert_eq!(b.controls.sh_deblocking_filter_disabled_flag, Some(i != 0));
        if i != 0 {
            assert_eq!(au.picture_header().ph_temporal_mvp_enabled_flag, Some(true));
        }
    }
    // VTM variants with the bottom filter disabled on every picture
    // or enabled with beta = -3 on all components instead of -2.
    let off = [&MIXED[..2404], &[0x4f], &MIXED[2408..]].concat();
    verify(
        &off,
        false,
        "2c75c2f46a8c3dc4a80db5b5693d154a4e4294a0f1dcb8ec5dfe7b92b9f6f5ca",
    );
    let offset = [
        &MIXED[..2405],
        &[0xf3, 0xcf],
        &MIXED[2407..4347],
        &[0x44, 0x79, 0xe7, 0xe0],
        &MIXED[4349..4585],
        &[0x1e, 0x79, 0xf8],
        &MIXED[4586..],
    ]
    .concat();
    verify(
        &offset,
        false,
        "2d08cbf7025e8e5f37093ef3a20b71cf715aa2e6d97b07147063801107ccd864",
    );
}

// VTM 24.0 encoder_lowdelay_P + lossless_mixed, CTU64, QP 30,
// SliceLevelDblk/Sao and one rectangle per 64x64 subpicture. Compare
// DecoderApp's 8-bit planes and DPH, then replay without any hash SEI.
fn check_subpicture_filters(bytes: &[u8], count: usize, expected: &str) {
    check_picture_filters(bytes, count, expected, |ctu| ctu);
}

fn check_picture_filters(bytes: &[u8], count: usize, expected: &str, owner: fn(usize) -> usize) {
    let pictures = super::reference_output(bytes, count, expected);
    let stripped = without_suffix_sei_from(bytes, 0);
    assert_eq!(stripped.len(), count);
    let mut order = VvcOutputOrder::default();
    let mut support = DecodeSupport::default();
    let mut decoder = Decoder::with_block_maps(1);
    for (au, pic) in stripped.iter().zip(pictures) {
        support
            .advance(au, &order.observe(au, ()).unwrap())
            .unwrap();
        let map = pic.block_map().unwrap();
        super::blocks::check_index(map);
        assert!(
            map.units()
                .iter()
                .all(|cu| cu.slice_index == owner(cu.ctu_address as usize))
        );
        let bare = decoder.decode(au).unwrap().unwrap();
        assert_eq!(bare.block_map(), Err(BlockMapError::BudgetExceeded));
        assert_eq!(bare.hash_checks().count(), 0);
        for c in 0..3 {
            assert!(bare.rows(c).eq(pic.rows(c)));
        }
    }
}

#[test]
fn subpicture_filters_preserve_motion_and_references_between_pictures() {
    // A lossless second slice after a filtered first slice. The first
    // stream closes the vertical seam. In the second the upper slice
    // reads across the horizontal seam before both P pictures use it.
    for (stream, expected) in [
        (
            include_bytes!("../vtm-subpic-local.vvc").as_slice(),
            "8f5e76138b19047249139b82416ec6b838d3a8b80fbf561f1528b8f337b20494",
        ),
        (
            include_bytes!("../vtm-subpic-open-tb.vvc").as_slice(),
            "0d2b37d1ed01745d24eeea6f5e883dd3691e34102d691a08feeb07fb3044d4ac",
        ),
    ] {
        for (i, au) in assemble(stream).iter().enumerate() {
            let [first, second] = au.slices() else {
                panic!("expected two subpictures")
            };
            for (slice, enabled) in [(first, true), (second, false)] {
                let sh = &slice.controls;
                assert_eq!(sh.sh_deblocking_filter_disabled_flag, Some(!enabled));
                assert_eq!(sh.sh_sao_luma_used_flag, Some(enabled));
                assert_eq!(sh.sh_sao_chroma_used_flag, Some(enabled));
                if i != 0 {
                    assert!(slice.collocated_reference(au.picture_header()).is_some());
                }
            }
        }
        check_subpicture_filters(stream, 3, expected);
    }
}

#[test]
fn subpicture_filters_use_the_q_side_for_deblocking_and_the_current_side_for_sao() {
    // Reverse the lossless side. The right slice's beta/tC offsets
    // are +12. Opening both SPS gates changes Y(63,0)/Y(64,0) from
    // 96/99 to 97/98 even though the left slice disables deblocking.
    check_subpicture_filters(
        include_bytes!("../vtm-subpic-dbf-closed.vvc"),
        1,
        "78ff30d838fbcb92f09132049a50a2bc9e8100228a1342a3d0e457c33fd3b02b",
    );
    check_subpicture_filters(
        include_bytes!("../vtm-subpic-dbf-open.vvc"),
        1,
        "51adcfb9f4edce3ad959619ca8cb6c1115fef873b4eaa31273eb45d078f80272",
    );
    // Identical VCL with SAO only on the left. Closing either PPS
    // gate suffices. With both open and SPS flags [1,0], the left
    // SAO still uses the right samples, changing 50 luma values.
    for bytes in [
        include_bytes!("../vtm-subpic-sao-slice.vvc"),
        include_bytes!("../vtm-subpic-sao-tile.vvc"),
    ] {
        check_subpicture_filters(
            bytes,
            1,
            "5c54ce9acf1f87b471db2faa19c05b300aaf7430dff2bf5ec1da513bdf77caa6",
        );
    }
    check_subpicture_filters(
        include_bytes!("../vtm-subpic-sao-open.vvc"),
        1,
        "c19d2815cfa3bef2af7315d9a3757c3edda381d8a3d7994d77d2ae787013a525",
    );
}

// VTM 24.0, two 64x64 subpictures, both PPS crossing flags set.
// These two IDRs allow filtering from only one side of the boundary.
const SUBPIC_CC: &[u8] = include_bytes!("../vtm-subpic-ccalf.vvc");

#[test]
fn subpicture_alf_and_cc_alf_follow_the_current_side_for_both_header_locations() {
    // PH controls, QP 30, SPS [1,0]. The left classification reaches
    // into the right slice. Symmetric clipping changed Y(60,0) to 150
    // instead of 153 and also changed both chroma planes.
    let ph = include_bytes!("../vtm-subpic-alf-ph.vvc");
    let unit = &assemble(ph)[0];
    assert_eq!(unit.picture_header().ph_alf_aps_id_luma, [7]);
    assert!(
        unit.slices()
            .iter()
            .all(|s| s.sh_alf_enabled_flag.is_none())
    );
    check_subpicture_filters(
        ph,
        1,
        "ae3ed06ab227f14271aa97400d994b034f64226ee57843f0e3642927f6635b9c",
    );

    // SH controls, QP 28, SPS [0,1]. Chroma is derived from
    // horizontal luma differences. Both CC filters read x-1 across
    // the seam even though both ordinary chroma ALF gates are off.
    for sh in assemble(SUBPIC_CC)[0].slices() {
        assert_eq!(sh.sh_alf_aps_id_chroma, None);
        assert_eq!(sh.sh_alf_cc_cb_aps_id, Some(7));
        assert_eq!(sh.sh_alf_cc_cr_aps_id, Some(7));
    }
    check_subpicture_filters(
        SUBPIC_CC,
        1,
        "111ca885ddd8054d9f8448f358f5a0c902395a0e9e618eaa057a95f41de76d9b",
    );
}

#[test]
fn subpicture_alf_rebinds_the_active_slice_after_an_inactive_picture() {
    // Lossless right slice. The left slice enables luma ALF on the
    // IDR and POC 2. POC 2 replaces APS 7 under the same ID.
    let stream = include_bytes!("../vtm-subpic-alf-p.vvc");
    let expected = "17f04a809df92df6afe0b3865e61fd07e8302277efd83120ed9af6f8efad36aa";
    let units = assemble(stream);
    assert_eq!(units[0].config().aps(), units[1].config().aps());
    assert_ne!(units[0].config().aps(), units[2].config().aps());
    for (i, au) in units.iter().enumerate() {
        let left = &au.slices()[0];
        assert_eq!(left.sh_alf_enabled_flag, Some(i != 1));
        if i != 1 {
            assert_eq!(left.sh_alf_aps_id_luma, [7]);
        }
        assert_eq!(au.slices()[1].sh_alf_enabled_flag, Some(false));
    }
    check_subpicture_filters(stream, 3, expected);

    // §7.4.3.6. Move the replacement to POC 1 as a suffix APS.
    // It only takes effect for POC 2, whose PH now needs a zero_byte.
    let mut suffix = stream[3890..3912].to_vec();
    assert_eq!(suffix[5], 0x89);
    suffix[5] = 0x91;
    let moved = [
        &stream[..3832],
        &suffix,
        &stream[3832..3890],
        &[0],
        &stream[3912..],
    ]
    .concat();
    let frames = assemble(&moved);
    assert_eq!(frames[1].config().aps(), units[1].config().aps());
    assert_eq!(
        frames[1].config_after_picture().unwrap().aps(),
        frames[2].config().aps()
    );
    assert_eq!(frames[2].required_suffix_aps().count(), 1);
    check_subpicture_filters(&moved, 3, expected);
}

#[test]
fn subpicture_alf_can_start_in_the_second_slice() {
    // Combine the left and right independent slices of two VTM streams
    // with identical SPS, PPS and PH, replacing only the DPH with the
    // combined planes' MD5. DecoderApp verified the IDR and both P frames.
    let stream = include_bytes!("../vtm-subpic-ccalf-right.vvc");
    let frames = assemble(stream);
    let first = &frames[0];
    assert_eq!(first.slices()[0].sh_alf_enabled_flag, Some(false));
    let right = &first.slices()[1];
    assert_eq!(right.sh_alf_aps_id_luma, [7]);
    assert_eq!(right.sh_alf_aps_id_chroma, Some(7));
    assert_eq!(right.sh_alf_cc_cb_aps_id, Some(7));
    assert_eq!(right.sh_alf_cc_cr_aps_id, Some(7));
    assert!(first.references_aps(&first.config().aps()[0]));
    check_subpicture_filters(
        stream,
        3,
        "5f090cfd37cf20c3d62ec1154c82c0b8ef1915fa0f74da6ea3ac3df3e08a410b",
    );
}

#[test]
fn subpicture_alf_resolves_component_ids_independently() {
    // Copy APS 7 as APS 6 and redirect only the right luma, CC-Cb
    // or CC-Cr reference. DecoderApp verified identical output for
    // every combination.
    let mut aps = SUBPIC_CC[133..170].to_vec();
    assert_eq!(aps[6], 7);
    aps[6] = 6;
    for (byte, mask) in [(831, 0x20), (832, 0x80), (832, 0x08)] {
        let mut bytes = SUBPIC_CC.to_vec();
        bytes[byte] ^= mask;
        bytes.splice(170..170, aps.iter().copied());
        check_subpicture_filters(
            &bytes,
            1,
            "111ca885ddd8054d9f8448f358f5a0c902395a0e9e618eaa057a95f41de76d9b",
        );
    }
}

#[test]
fn subpicture_alf_uses_distinct_coefficients_independent_of_prefix_order() {
    // VTM 24.0 lowdelay_P, QP 28, 128x64 8-bit 4:2:0, CTU64, TMVP,
    // one independent rectangle per tile. Join two synthetic moving
    // gradients with identical SPS, PPS and PH. Relabel the right APS
    // and SH references from 7 to 6 without changing either CABAC stream.
    // DecoderApp verified all three pictures with both APS orders.
    let stream = include_bytes!("../vtm-subpic-alf-ids.vvc");
    let reversed = [
        &stream[..133],
        &stream[191..229],
        &stream[133..191],
        &stream[229..],
    ]
    .concat();
    for bytes in [stream.as_slice(), &reversed] {
        let frames = assemble(bytes);
        let first = &frames[0];
        assert_eq!(first.config().aps().len(), 2);
        assert!(
            first
                .config()
                .aps()
                .iter()
                .all(|aps| first.references_aps(aps))
        );
        for (slice, id) in first.slices().iter().zip([7, 6]) {
            assert_eq!(slice.sh_alf_aps_id_luma, [id]);
            assert_eq!(slice.sh_alf_aps_id_chroma, Some(id));
            assert_eq!(slice.sh_alf_cc_cb_aps_id, Some(id));
            assert_eq!(slice.sh_alf_cc_cr_aps_id, Some(id));
        }
        check_subpicture_filters(
            bytes,
            3,
            "676d6e701f3180fab21cda6b47a92a7b276e82638b817929455aa05784ebe18e",
        );
    }
}

// VTM 24.0, encoder_lowdelay_P, CTU64, QP 28, 8-bit 4:2:0 moving
// gradients. Two one-column tiles with both crossing permissions.
// Clone APS 7 as 6 with opposite coefficient signs. Insert only the
// alf_luma_prev_filter_idx bypass bin after each alf_use_aps_flag.
// DecoderApp verified the otherwise unchanged CABAC decisions, all
// three reconstructed pictures and their recomputed per-plane DPH.
const ORDERED_ALF: &[u8] = include_bytes!("../vtm-alf-order.vvc");
const ORDERED_ALF_WPP: &[u8] = include_bytes!("../vtm-alf-order-wpp.vvc");

#[test]
fn picture_alf_preserves_slice_slot_order_across_wpp_restarts() {
    for (stream, subpictures, wpp, chroma_ids, expected) in [
        // A single explicit subpicture. Both CTBs choose slot zero.
        // Only the luma list order changes between the ALF controls.
        (
            ORDERED_ALF,
            Some(1),
            false,
            [7, 7],
            "c13f438587588f984f680f113430cb3837328a1730d4e1654d325cfe179e6314",
        ),
        // No subpicture syntax. Both slices choose slot zero and then
        // slot one after the WPP restart. Chroma and CC also change APS.
        (
            ORDERED_ALF_WPP,
            None,
            true,
            [7, 6],
            "6d2cdaa8c1e6bf2c8fb425457e515b646661e562e7019f65e1dd03dd48da6431",
        ),
    ] {
        let first = &assemble(stream)[0];
        let seq = first.config().sequence();
        assert_eq!(
            seq.subpictures.as_ref().map(|s| s.regions.len()),
            subpictures
        );
        assert_eq!(
            seq.prefix
                .sample_format
                .unwrap()
                .sps_entropy_coding_sync_enabled_flag,
            wpp
        );
        assert_eq!(first.slices().len(), 2);
        for ((sh, ids), chroma_id) in first.slices().iter().zip([[7, 6], [6, 7]]).zip(chroma_ids) {
            assert_eq!(sh.sh_alf_aps_id_luma, ids);
            let chroma = Some(chroma_id);
            assert_eq!(sh.sh_alf_aps_id_chroma, chroma);
            assert_eq!(sh.sh_alf_cc_cb_aps_id, chroma);
            assert_eq!(sh.sh_alf_cc_cr_aps_id, chroma);
            assert_eq!(
                sh.controls.sh_entry_point_offset_minus1.len(),
                usize::from(wpp)
            );
        }
        check_picture_filters(stream, 3, expected, |address| address % 2);
    }
}

#[test]
fn picture_alf_rejects_conflicting_prefixes_before_binding_either_slice() {
    for stream in [ORDERED_ALF, ORDERED_ALF_WPP] {
        let first = &assemble(stream)[0];
        let mut nals: Vec<_> = first.units().iter().map(|(n, ())| n.clone()).collect();
        let [a, b] = first.config().aps() else {
            panic!("expected two ALF APSs")
        };
        let at = nals.iter().position(|n| n == a).unwrap();
        nals.insert(at, a.clone());
        let repeated = VvcAccessUnit::try_new(None, nals.clone()).unwrap();
        assert_eq!(repeated.config(), first.config());

        // §7.4.3.6. Repeat the same prefix ID with the other APS's
        // coefficients. The following valid copy must not mask it.
        let mut payload = b.payload().to_vec();
        payload[0] = a.payload()[0];
        nals[at] = codec_vvc::VvcNalUnit::try_new(a.header(), payload.into()).unwrap();
        assert!(matches!(
            VvcAccessUnit::try_new(None, nals),
            Err(super::VvcCodecError::InvalidPicture {
                reason: "conflicting parameter sets in one picture"
            })
        ));
    }
}

#[test]
fn picture_alf_keeps_slice_filters_when_both_p_slices_disable_alf() {
    // Unmodified VTM 24.0 lowdelay_P + lossless_mixed, 128x64, CTU64,
    // QP 28, SliceLosslessArray=1. DBF and SAO stay active on the left.
    let stream = include_bytes!("../vtm-alf-switch.vvc");
    for (i, au) in assemble(stream).iter().enumerate() {
        let [a, b] = au.slices() else {
            panic!("expected two slices")
        };
        assert_eq!(a.sh_alf_enabled_flag, Some(i == 0));
        assert_eq!(b.sh_alf_enabled_flag, Some(false));
        for (slice, active) in [(a, true), (b, false)] {
            assert_eq!(slice.controls.sh_sao_luma_used_flag, Some(active));
            assert_eq!(
                slice.controls.sh_deblocking_filter_disabled_flag,
                Some(!active)
            );
        }
    }
    check_picture_filters(
        stream,
        3,
        "5e525a837aa3a13c244864bebab79d9a70db2398486a44fe0118095fa2026cda",
        |ctu| ctu,
    );
}

#[test]
fn all_slice_leaves_and_reference_slots_match_vtm_in_decoding_order() {
    for (bytes, count, expected, pixels) in [
        (
            GRID,
            5,
            "3eff4c97ec833b804aca7f1f9ce63f8814d6660a4ea7945647cc01ec6076551b",
            "4f8cbd6888142fe42a5feb5facc8988bec1edde3739756ed7ae251006414dcc3",
        ),
        (
            EDGES,
            5,
            "066284343edc6caedd6dff82f8463fcdd437f4cdad1210f1c669fe53b5c4c338",
            "8729724b75ce7622c220ff5c92977d2ebaa007d632e393ba4d62b93995794ac6",
        ),
        (
            TILE_B,
            5,
            "11f1b4a086998fec1b31ae7f04438801f866cd76b9b757342b1f9e0f1eda12ac",
            "bd138e69096f9925a88c307415683678cd5a5778eb23602129aa4774d7d70d65",
        ),
        (
            TILE_P,
            3,
            "8e313a1f4e38cd52dfa180f6d9b2f4fddafffdb3fdc4264bfb0d0d079947e8a2",
            "e97331ce18a6d2e7501e40e2f002776a398c860d82d828afa4adbf593612190e",
        ),
    ] {
        let pictures = alongside(bytes, 256 * 1024);
        assert_eq!(pictures.len(), count);
        assert_eq!(trace_digest(&pictures, true), expected);
        let mut hash = Sha256::new();
        for pic in &pictures {
            assert!(pic.hash_checks().eq([HashCheck::Compared {
                method: HashMethod::Md5,
                y: true,
                chroma: Some([true, true]),
            }]));
            for component in 0..3 {
                for &sample in pic.rows(component).flatten() {
                    hash.update(sample.to_le_bytes());
                }
            }
        }
        assert_eq!(format!("{:x}", hash.finalize()), pixels);
    }
    let pictures = alongside(MIXED, 256 * 1024);
    assert_eq!(
        trace_digest(&pictures, true),
        "5dad9557a59677ba360936b02489043e366228d9104a34a489cd44e4734889c6"
    );
    let map = pictures[0].block_map().unwrap();
    assert_eq!(map.at(0, 63).unwrap().slice_qp_y, 28);
    assert_eq!(map.at(0, 64).unwrap().slice_qp_y, 30);
}

#[test]
fn tile_entry_offsets_and_implicit_boundaries_must_match_real_termination() {
    for (bytes, tiles, offsets) in [(TILE_B, 4, 3), (TILE_P, 2, 0)] {
        for au in assemble(bytes) {
            let [sh] = au.slices() else {
                panic!("expected one slice")
            };
            let grid = au.config().picture().grid.as_ref().unwrap();
            let [rect] = grid.rectangular_slices() else {
                panic!("expected one rectangle")
            };
            assert_eq!(rect.width_in_tiles * rect.height_in_tiles, tiles);
            assert_eq!(grid.pps_loop_filter_across_tiles_enabled_flag, Some(false));
            assert_eq!(sh.controls.sh_entry_point_offset_minus1.len(), offsets);
        }
    }
    // The original offsets minus one are [413,629,572]. Each edit is
    // still in bounds, but one subset now ends a byte early or late.
    let mut short = TILE_B.to_vec();
    short[195] ^= 0x20;
    let mut long = TILE_B.to_vec();
    long[196] ^= 0x08;
    assert_eq!(
        assemble(&short)[0].slices()[0]
            .controls
            .sh_entry_point_offset_minus1,
        [413, 628, 572]
    );
    assert_eq!(
        assemble(&long)[0].slices()[0]
            .controls
            .sh_entry_point_offset_minus1,
        [413, 629, 573]
    );
    // Truncate the final tile in the IDR without explicit entries.
    let truncated = [&TILE_P[..1600], &TILE_P[2142..]].concat();
    for bytes in [short, long, truncated] {
        let broken = assemble(&bytes);
        for mut dec in [Decoder::default(), Decoder::with_block_maps(256 * 1024)] {
            assert!(dec.decode(&broken[0]).is_err());
            assert!(matches!(
                dec.decode(&broken[1]),
                Err(DecodeError::MissingReference)
            ));
        }
    }
}

#[test]
fn wavefront_and_cross_tile_filters_both_preserve_coding_units() {
    // Both sequences exercise CABAC EPBs. DecoderApp and FFmpeg agree
    // on the samples (vvenc_native_planes_match_ffmpeg_across_coding_tools).
    let wpp = alongside(include_bytes!("../vvenc-wpp.vvc"), 512 * 1024);
    assert_eq!(wpp.len(), 3);
    for (pic, count) in wpp.iter().zip([581, 509, 512]) {
        assert_eq!(pic.block_map().unwrap().units().len(), count);
    }
    let tiled = alongside(include_bytes!("../vvenc-tiles.vvc"), 512 * 1024);
    assert_eq!(tiled.len(), 3);
    for (pic, count) in tiled.iter().zip([716, 458, 512]) {
        let map = pic.block_map().unwrap();
        super::blocks::check_index(map);
        assert_eq!(map.units().len(), count);
        assert!(map.units().iter().all(|cu| cu.slice_index == 0));
    }
}

#[test]
fn exhausting_the_map_in_a_later_region_preserves_all_reference_regions() {
    // MIXED has 251 leaves in its upper strip and 342 in the whole
    // IDR. TILE_B has 341 in the IDR and at most 243 afterwards.
    for bytes in [MIXED, TILE_B] {
        let mut small = Decoder::with_block_maps(4096 + 285 * size_of::<CodingUnit>());
        let mut plain = Decoder::default();
        for (i, au) in assemble(bytes).iter().enumerate() {
            let a = plain.decode(au).unwrap().unwrap();
            let b = small.decode(au).unwrap().unwrap();
            if i == 0 {
                assert_eq!(b.block_map(), Err(BlockMapError::BudgetExceeded));
            } else {
                assert!(b.block_map().is_ok());
            }
            for c in 0..3 {
                assert!(a.rows(c).eq(b.rows(c)));
            }
        }
    }
}

#[test]
fn a_failed_later_slice_cannot_commit_an_earlier_region_or_its_motion() {
    // Keep both IDR headers, truncate the second CABAC payload and
    // retain the two complete following pictures in the same assembly.
    let broken = assemble(&[&MIXED[..2510], &MIXED[4265..]].concat());
    let good = assemble(MIXED);
    for mut decoder in [Decoder::default(), Decoder::with_block_maps(256 * 1024)] {
        assert!(decoder.decode(&broken[0]).is_err());
        assert!(matches!(
            decoder.decode(&broken[1]),
            Err(DecodeError::MissingReference)
        ));
        let first = decoder.decode_without_block_map(&good[0]).unwrap().unwrap();
        assert_eq!(first.block_map(), Err(BlockMapError::Disabled));
        let p = decoder.decode(&good[1]).unwrap().unwrap();
        let last = decoder.decode(&good[2]).unwrap().unwrap();
        let reference = alongside(MIXED, 256 * 1024);
        for (pic, expected) in [(&p, &reference[1]), (&last, &reference[2])] {
            for channel in 0..3 {
                assert!(pic.rows(channel).eq(expected.rows(channel)));
            }
            if let Ok(map) = pic.block_map() {
                assert_eq!(map, expected.block_map().unwrap());
            }
        }
    }
}

#[test]
fn each_slice_checks_its_own_last_cabac_byte_before_committing_any_region() {
    // VTM 24.0 rejects each single-bit edit in BinDecoder::finish.
    // The byte index inside slice_data excludes the NAL header, the
    // aligned SH (D_HEADER) and escapes. It includes any WPP subsets.
    const STOP: &str = "rbsp_stop_one_bit";
    const ZERO: &str = "rbsp_alignment_zero_bit";
    for (stream, picture, edit, index, byte, field) in [
        (ROWS, 1, 4573, 0, 51, ZERO),
        (COLUMNS, 0, 4420, 1, 2119, STOP),
        (FOUR, 0, 1265, 0, 1109, STOP),
        (GRID, 1, 3262, 3, 211, ZERO),
        (EDGES, 0, 2193, 1, 1076, STOP),
        (MIXED, 1, 4386, 1, 37, ZERO),
    ] {
        check_termination(
            stream,
            picture,
            edit,
            &format!("VVC slice {index}, CABAC end in slice data RBSP byte {byte}"),
            field,
        );
    }
}

// VTM 24.0, CTU32, alternating full and half dimensions. POC 2
// mixes the scaled POC 1 and native POC 0 in both lists. POC 3
// predicts from POC 2. In 4:2:0 the slices split a single tile
// into strips. In 4:4:4 each slice covers a complete tile column.
// The full pictures are 64x64 or 112x112. The latter have 1+2+1
// CTU rows or columns with partial edge CTUs.
const RPR_STRIPS: &[u8] = include_bytes!("../vtm-rpr-wpp-strips.vvc");
const RPR_COLUMNS: &[u8] = include_bytes!("../vtm-act-rpr-wpp-slices.vvc");
const RPR_UNEVEN_STRIPS: &[u8] = include_bytes!("../vtm-rpr-strips.vvc");
const RPR_UNEVEN_COLUMNS: &[u8] = include_bytes!("../vtm-act-rpr-columns.vvc");
// VTM's reconstruction, deblocking and SAO traces differ on all
// three planes at POC 2. On the single-tile 4:4:4 POC 1, SAO changes
// 615, 759 and 701 samples respectively in one continuous CABAC stream.
const RPR_FILTERED_STRIPS: &[u8] = include_bytes!("../vtm-rpr-strip-sao.vvc");
const RPR_FILTERED_COLUMNS: &[u8] = include_bytes!("../vtm-act-rpr-slice-sao.vvc");
const RPR_FILTERED_STRIPS_TRACE: &str =
    "884aa16b4d685527c0d2fb3fd375f4d152f9f483136301a37fe084ac64c30fc5";
const RPR_FILTERED_COLUMNS_TRACE: &str =
    "6302f596cf46047d5bd80439c9fcdfa36a187cb057c46bbfffc14dce7b30fbd7";

#[test]
fn slices_keep_their_reference_scales_and_cabac_origins() {
    for (stream, wpp, offsets, act, trace, digests) in [
        (
            RPR_STRIPS,
            true,
            &[None, None][..],
            "0000",
            "1e754cd41b8a958d38cc14c23e1b3841f20d9888cb6cd62a574beb8fae7773f9",
            [
                "500f4756f2d3bfceefa01dec6d4074d9adb4e48d83adaaf1faf71c7dbb158222",
                "54b1cb99db6ff568cbcef3b2f0f21dd319562dc369d9210508affe1880a40797",
                "b93e98a77a58c6275108b08d6572cfa7df7197680e6c9f874ba5ce47871c8c7f",
                "be5e207f110c31759a7ad19af6a68ebfa304dbe22753da37d206e676f75a40b4",
            ],
        ),
        (
            RPR_COLUMNS,
            true,
            &[Some(15), Some(2)],
            "1111",
            "c462b19c78dcbc9c3278f6d3f0f31edc64ee9c1111ae4f8516a162455d9ec683",
            [
                "7c51de247f0943bcdb61765f04119ce5c176435256d2a7dda30ea505815c383e",
                "b2cc3a632dbb8d86d7db489df9539c3e4870f81d7bd7daf0d7c6c38a8b8d2729",
                "75ba77bcecbd14725d10dca7abfc83d31fe79348404a45ead3a2dd3813c329d0",
                "313030c718f9bc2fe25e4a78a8910cbab71320047993376de60b20ff1d5c0753",
            ],
        ),
        (
            RPR_UNEVEN_STRIPS,
            false,
            &[None; 3],
            "0000000000000000000000",
            "46a9f1dd91fe9c6699d5610c7a539f310c4f018891bd73f01f7f861440486c8f",
            [
                "769a468309559ad121a63b29b3bed8216e9229dd2ffb89bc70019308f66585f0",
                "5b4c89b438efee5b9450d7fc279e20c54f848752eae6cf32c9af9ed3379f1169",
                "1cc0fc1a474f924e7c68bd8ee95c3018bd7cab4dc3d2831c7efb1210fd5e9e45",
                "47d36f9372bd59836c8832f354c1a0c3e02271a0c46bc831e46685c335843ac5",
            ],
        ),
        (
            RPR_UNEVEN_COLUMNS,
            false,
            &[None; 3],
            "1100011111100000000000",
            "5c764eb9a907b13690a9dbe3d127a38969a3aaf7e2a48d32285220960d5cd321",
            [
                "aeadd3823744bcfb8e5db4c405c7ce8fd1e43be4014eb65c3f1afa85159cae58",
                "f499888bce99922e0e34287783e32609820665024b1fcdb7470141e7eebe05dc",
                "605204706d2a874835d762ca3d0c34a4724e5de3ccff8b716a835cfe5b3ca475",
                "2a15af6e65841a0fcb62dd724cb5121ca9f44369434d746cb44a61ff3f917d5a",
            ],
        ),
        (
            RPR_FILTERED_COLUMNS,
            false,
            &[None; 3],
            "0001101110111110001011",
            RPR_FILTERED_COLUMNS_TRACE,
            [
                "61a05c53f97b0e858841490fa9a4df6b83224b18b9988ec41e2c8ee441c8a6c6",
                "15705c970ea5247baeb3c94a326a5bafb5f95866cd484233ec14954ad6023d82",
                "d9d292921b2042b2421be7715a3c46272d9faecc65958d905e9e87eedeeb2b0c",
                "a0fdb1bbb36221a5bf7a79dc3fa925dfbcb3981bc1cf943679f5af86ac621a31",
            ],
        ),
        (
            RPR_FILTERED_STRIPS,
            true,
            &[None; 3],
            "0000000000000000000000",
            RPR_FILTERED_STRIPS_TRACE,
            [
                "fed689fe11136f1c13eba9079a26505990b0d6cd2c50a62f900ed677e159a98f",
                "71f58fa8f939275f5af76d0d3745f20a47b322494fbafc64a1721306a2a08f1b",
                "1f9fbb550970826f59e536da6407f34b2c9a89285600c065c2569fa5d70a5afe",
                "e541f33c3c668f225161d34346704c44ff80e80118c1be58d1df0e452cb7b5b9",
            ],
        ),
    ] {
        let pictures = check_rows(stream, &[], trace, digests);
        let stripped = without_suffix_sei_from(stream, 0);
        let slices = stripped[2].slices();
        let format = stripped[2]
            .config()
            .sequence()
            .prefix
            .sample_format
            .unwrap();
        assert_eq!(format.sps_entropy_coding_sync_enabled_flag, wpp);
        assert_eq!(slices.len(), offsets.len());
        if stream == RPR_FILTERED_COLUMNS || stream == RPR_FILTERED_STRIPS {
            let grid = stripped[2].config().picture().grid.as_ref().unwrap();
            assert_eq!(grid.pps_loop_filter_across_slices_enabled_flag, Some(false));
            assert_eq!(stripped[1].slices().len(), 1);
            for au in &stripped {
                assert_eq!(
                    au.config().picture().pps_deblocking_filter_disabled_flag,
                    Some(false)
                );
                for slice in au.slices() {
                    assert_eq!(slice.controls.sh_sao_luma_used_flag, Some(true));
                    assert_eq!(slice.controls.sh_sao_chroma_used_flag, Some(true));
                }
            }
        }
        for (slice, offset) in slices.iter().zip(offsets) {
            assert_eq!(
                slice.controls.sh_entry_point_offset_minus1,
                offset.as_slice()
            );
        }
        let map = pictures[2].block_map().unwrap();
        assert!(
            map.units()
                .iter()
                .map(|cu| b'0' + u8::from(cu.cu_act_enabled_flag))
                .eq(act.bytes())
        );
        let mut decoder = Decoder::with_block_maps(256 * 1024);
        for (i, au) in stripped.iter().enumerate() {
            let pic = if i == 3 {
                let pic = decoder.decode(au).unwrap().unwrap();
                assert_eq!(pic.block_map(), pictures[i].block_map());
                pic
            } else {
                decoder.decode_without_block_map(au).unwrap().unwrap()
            };
            assert_eq!(pic.hash_checks().count(), 0);
            assert_eq!(super::native_sha256(&pic), digests[i]);
        }
    }
}

// VTM 24.0 lowdelay_P, 128x128 and 64x64 YUV420p8, QP 28, CTU64,
// WPP, DBF and SAO. Each full-resolution slice occupies a complete
// tile. POC 2 mixes scaled POC 1 with native POC 0 and replaces APS 7.
const RPR_ALF_COLUMNS: &[u8] = include_bytes!("../vtm-rpr-wpp-slice-alf.vvc");

#[test]
fn resampled_tiles_apply_alf_before_the_next_picture_uses_them() {
    check_picture_filters(
        RPR_ALF_COLUMNS,
        4,
        "393d19a0f5269c697e3dab6469f92ad7178212029dfe91c1c93168f2385b4f5b",
        |ctu| ctu % 2,
    );

    // Repeat PPS 0 just before POC 2, opening only the slice boundary.
    // With unchanged VCLs DecoderApp changes 1070 samples on POC 2
    // and 296 on the single-slice POC 3. Drop the original DPH.
    let mut bytes = RPR_ALF_COLUMNS.to_vec();
    open_resampled_columns(&mut bytes);
    let frames = without_suffix_sei_from(&bytes, 0);
    let grid = frames[2].config().picture().grid.as_ref().unwrap();
    assert_eq!(grid.pps_loop_filter_across_slices_enabled_flag, Some(true));
    assert_eq!(frames[2].slices().len(), 2);
    for (sh, offset) in frames[2].slices().iter().zip([5, 260]) {
        assert_eq!(sh.sh_alf_aps_id_luma, [7]);
        assert_eq!(sh.sh_alf_aps_id_chroma, Some(7));
        assert_eq!(sh.controls.sh_entry_point_offset_minus1, [offset]);
    }
    let pics = check_crossing_references(
        &frames,
        "2b192a0e657f2ce1f1c76d7f74966488a8abd38122f5fa92b105c7ebe8d2606f",
    );
    super::assert_motion(&pics[2], (0, 0), 0, 1, [0, 0]);
    super::assert_motion(&pics[2], (64, 0), 1, 0, [-592, 448]);
    super::assert_motion(&pics[2], (92, 16), 0, 1, [12, 1268]);
}

fn open_resampled_columns(bytes: &mut Vec<u8>) {
    let mut pps = RPR_ALF_COLUMNS[114..134].to_vec();
    assert_eq!(pps[13], 0x2d);
    pps[13] |= 0x02;
    bytes.splice(3098..3098, pps);
}

#[test]
fn resampled_sao_uses_each_destination_column_component_mask() {
    // POC 2 VCLs from VTM 24.0, same CTU64/WPP settings, GOP 4.
    // Flat chroma or luma on POC 0 and a sawtooth on Y or Cb on
    // POC 2 select SAO on Y or CbCr only. Remap the RPL index
    // and ALF IDs to RPR_ALF_COLUMNS without changing CABAC.
    let y = [
        0x00, 0x00, 0x01, 0x00, 0x01, 0x14, 0xff, 0x94, 0x8a, 0x8b, 0x1a, 0xb8, 0x9c, 0xfc, 0x23,
        0x3f, 0x40, 0x55, 0x7a, 0xb8, 0xf9, 0x64, 0xc3, 0x71, 0x5c, 0x4b, 0x76, 0x14, 0x0e, 0x15,
        0x56, 0x89, 0x2e, 0xf3, 0x20, 0xa0, 0xbc, 0xd8, 0xae, 0x79, 0xa1, 0x1a, 0xcd, 0xaf, 0x13,
        0x98, 0xb5, 0xb2, 0xb9, 0xe6, 0x81, 0x7a, 0x50, 0xb1, 0xb2, 0x80, 0x71, 0x36, 0x0c, 0x6f,
        0x7c, 0xd8, 0xbb, 0x80,
    ];
    let c = [
        0x00, 0x00, 0x01, 0x00, 0x01, 0x14, 0xff, 0x94, 0x89, 0x8b, 0x1a, 0x88, 0xa2, 0xfb, 0x36,
        0xf8, 0x56, 0x8a, 0x73, 0x9f, 0x09, 0x46, 0xf2, 0xdc, 0x16, 0xa8, 0x86, 0xaf, 0xf5, 0x31,
        0x4e, 0xc2, 0xa3, 0x2e, 0x26, 0xd7, 0x9f, 0x34, 0x5d, 0x36, 0xae, 0x54, 0x5c, 0xca, 0x0f,
        0x7e, 0xd1, 0xe4, 0x98, 0x90, 0x5d, 0x68, 0x6e, 0x08, 0xa1, 0x10, 0x6b, 0xfe, 0x4a, 0xdf,
        0x7d, 0x0e, 0xa7, 0xcf, 0xc2, 0xbe, 0x26, 0x25, 0x25, 0x9e, 0x15, 0xbf, 0x70, 0xd0, 0x8f,
        0x2b, 0xa3, 0x98, 0xd3, 0x70,
    ];
    // Flat and original right-hand column, DBF disabled in both SHs.
    // With identical pre-SAO samples DecoderApp changes only x=64
    // (x=32 for chroma) or x=63 (x=31) at SAO when opening the seam.
    let off = [
        0x00, 0x00, 0x01, 0x00, 0x01, 0x14, 0xff, 0x94, 0x88, 0xce, 0xc0, 0x08, 0xf8, 0xec, 0x7e,
        0x35, 0x13, 0x76, 0xc6, 0xae, 0x99, 0xbd, 0x4a,
    ];
    let mut both = RPR_ALF_COLUMNS[3160..3663].to_vec();
    both[5] &= !0x40;
    both.splice(9..13, [0xc2, 0x60, 0x90]);

    for (left, right, flags, closed, open) in [
        (
            &y[..],
            &c[..],
            [true, false],
            "7fe85ee253cbdc44a257ad2af119ca43a601a94919624ab0ff9aecf10f3c3013",
            "be1f03e8753604e21730941788fb84678d55cbf991b4bb103f4006a424824abf",
        ),
        (
            &c[..],
            &y[..],
            [false, true],
            "ec94bf4b42e1e1998646346a055124eac6f19479498ad41838bb8b35621ab7ba",
            "a563ecea0495b7fe317d0fa8dc2556d936b496383a688752b312b137acead672",
        ),
        (
            &off[..],
            &both[..],
            [false, false],
            "0d14c4465a6cfbbaae9c298117c1332d897e2057f21a0453d3f544c9f619ee29",
            "e8bf8dc051f4101f26f2b0a5f936cf122540101486ef455146c78c44642bae24",
        ),
        (
            &both[..],
            &off[..],
            [true, true],
            "5b146dbba309b951f6cbef1d6658cc3b2ddef5fdeb86bf5311fda51f6ead2d74",
            "ea9238766903f78643308d2edcbbf0e7658004e6e49f4f7e3054638aead82364",
        ),
    ] {
        let mut slices = [left, right].concat();
        slices[left.len() + 5] |= 0x40; // sh_slice_address = 1
        let mut bytes = RPR_ALF_COLUMNS.to_vec();
        bytes.splice(3136..3663, slices);
        for (crossing, digest) in [(false, closed), (true, open)] {
            if crossing {
                open_resampled_columns(&mut bytes);
            }
            let frames = without_suffix_sei_from(&bytes, 2);
            assert_eq!(frames[2].slices().len(), 2);
            for (sh, expected) in frames[2].slices().iter().zip([flags, flags.map(|v| !v)]) {
                assert_eq!(
                    [
                        sh.controls.sh_sao_luma_used_flag,
                        sh.controls.sh_sao_chroma_used_flag
                    ],
                    expected.map(Some)
                );
            }
            check_crossing_references(&frames, digest);
        }
    }
}

// Same VTM 24.0 lowdelay_P settings, CTU32. RectSlicePositions
// "0 7 8 15" splits a single tile after the second row of CTUs.
const RPR_ALF_STRIPS: &[u8] = include_bytes!("../vtm-rpr-wpp-strip-alf.vvc");

#[test]
fn resampled_strips_clip_each_filter_at_the_slice_edge_inside_a_tile() {
    // Encoding with TileRowHeightArray="2 2" instead of "4" changes
    // only PPS 0. DecoderApp produces identical samples in both layouts.
    let mut tiles = RPR_ALF_STRIPS.to_vec();
    tiles.splice(126..134, [0xb2, 0xd2, 0x10, 0x07, 0x18, 0x58, 0x08]);
    for (stream, second_tile, end, repeat, flag) in [
        (RPR_ALF_STRIPS, 0, 134, 3141, 0x02),
        (&tiles[..], 1, 133, 3140, 0x20),
    ] {
        check_picture_filters(
            stream,
            4,
            "caacb30d5d8bf3fd59b0bc7abcc1059cef1233a5607756bf9a6fed46a0dfc0f6",
            |ctu| ctu / 8,
        );
        let frames = assemble(stream);
        let grid = frames[2].config().picture().grid.as_ref().unwrap();
        assert_eq!(grid.pps_log2_ctu_size_minus5, 0);
        assert_eq!(grid.pps_tile_column_width_minus1, [3]);
        assert_eq!(grid.pps_loop_filter_across_slices_enabled_flag, Some(false));
        assert!(
            grid.rectangular_slices()
                .iter()
                .map(|r| (r.first_tile, r.top_in_ctus, r.height_in_ctus))
                .eq([(0, 0, 2), (second_tile, 2, 2)])
        );
        for (sh, offset) in frames[2].slices().iter().zip([205, 183]) {
            assert_eq!(sh.sh_alf_aps_id_luma, [7]);
            assert_eq!(sh.sh_alf_aps_id_chroma, Some(7));
            assert_eq!(sh.controls.sh_entry_point_offset_minus1, [offset]);
        }

        // Open just the POC 2 seam. DecoderApp changes 701 samples
        // after DBF, SAO and ALF, and 151 on the following picture.
        let mut pps = stream[113..end].to_vec();
        pps[14] |= flag;
        let mut open = stream.to_vec();
        open.splice(repeat..repeat, pps);
        let frames = without_suffix_sei_from(&open, 0);
        let grid = frames[2].config().picture().grid.as_ref().unwrap();
        assert_eq!(grid.pps_loop_filter_across_slices_enabled_flag, Some(true));
        check_crossing_references(
            &frames,
            "7279164f69906d87a43a4b4df14652ff6220cecc28b6fc42e3555dd3d52f0999",
        );
    }
}

// Repeat POC 0's APS as ID 6 either side of POC 2's replacement
// for ID 7. Select 6 on one strip for Y and on the other for CbCr.
fn resampled_strip_aps(y: usize, c: usize, prefix: usize) -> Vec<u8> {
    let mut bytes = RPR_ALF_STRIPS.to_vec();
    let mut aps = bytes[134..180].to_vec();
    assert_eq!(aps[6], 7);
    aps[6] = 6;
    bytes[y] ^= 0x10;
    bytes[c] ^= 0x80;
    bytes.splice(prefix..prefix, aps);
    bytes
}

#[test]
fn resampled_strips_bind_luma_and_chroma_aps_by_slice() {
    // DecoderApp 24.0 changes only the selected halves of POC 2's
    // planes, then 906 or 820 samples on the single-slice POC 3.
    for (y, c, ids, digest) in [
        (
            3186,
            3625,
            [6, 7],
            "407e13b7357a5f3b5b8cc0de81e7ee02b7a43dbcc09854b97cbdb91576934433",
        ),
        (
            3624,
            3187,
            [7, 6],
            "4092655d8862ebf256c872484ffbe40905ab9de359afaf6633257d4d059c55ed",
        ),
    ] {
        for prefix in [3141, 3172] {
            let bytes = resampled_strip_aps(y, c, prefix);
            let frames = without_suffix_sei_from(&bytes, 2);
            for (sh, [luma, chroma]) in frames[2].slices().iter().zip([ids, [ids[1], ids[0]]]) {
                assert_eq!(sh.sh_alf_aps_id_luma, [luma]);
                assert_eq!(sh.sh_alf_aps_id_chroma, Some(chroma));
            }
            check_crossing_references(&frames, digest);
        }
    }
}

#[test]
fn resampled_strip_aps_do_not_override_deblocking_constraints() {
    let mut bytes = resampled_strip_aps(3186, 3625, 3141);
    bytes[3627 + 46] ^= 2; // Change only the second slice's beta offset.
    let frames = without_suffix_sei_from(&bytes, 2);
    let mut order = VvcOutputOrder::default();
    let mut support = DecodeSupport::default();
    let mut decoder = Decoder::default();
    for au in &frames[..2] {
        support
            .advance(au, &order.observe(au, ()).unwrap())
            .unwrap();
        decoder.decode(au).unwrap().unwrap();
    }
    let au = &frames[2];
    let rejected = |e| {
        matches!(
            e,
            DecodeError::Unsupported("per-slice deblocking overrides")
        )
    };
    assert!(
        support
            .advance(au, &order.observe(au, ()).unwrap())
            .is_err_and(rejected)
    );
    assert!(decoder.decode(au).is_err_and(rejected));
    assert!(matches!(
        decoder.decode(&frames[3]),
        Err(DecodeError::MissingReference)
    ));
}

#[test]
fn resampling_never_clips_a_filter_at_an_open_slice_boundary() {
    // VTM 24.0 decodes these same VCLs with the PPS crossing flags set
    // and DPH removed. The modified reference changes POC 1, and the
    // next three slices need access to each other's deblocked samples.
    for (stream, switches, trace, digests) in [
        (
            RPR_FILTERED_STRIPS,
            &[(88, 0x08)][..],
            RPR_FILTERED_STRIPS_TRACE,
            [
                "d80f46d9ab4fed0b7add2afbe53e4f1d50c97e2ff1861683f5921ffe85338c7b",
                "fa2b459dea0272e72ca668121537889ed98860c66b99655c4367740f6fd426d8",
                "d426c7e907e81c275d7abd95549688a55aa9c3dcbb24b36b7f78d6e0e77abb49",
                "edb261a057d15e67fec76c85748a3b7bd2bbf6312ea4e88615658d6f32a319e1",
            ],
        ),
        (
            RPR_FILTERED_COLUMNS,
            &[(84, 0x20), (85, 0x04)],
            RPR_FILTERED_COLUMNS_TRACE,
            [
                "427f8598fb0f5e0b37ffeba69391bb1e36ac0b6dc37839bb71c1f2157596027d",
                "14550888f1543ee090a8c04aa8b26510d9771658a03b1b714e4b50efa00f038c",
                "7632450fd6aa5edaf62b6db9cbde58b7b2e803c6f8f4c43a7c206d95f9d3aacb",
                "9affa88cbaf50e264781b52e113d0dc8657075f7d4e6b46bc297a002f53fe538",
            ],
        ),
    ] {
        let mut changed = stream.to_vec();
        for &(byte, mask) in switches {
            changed[byte] |= mask;
        }
        let frames = without_suffix_sei_from(&changed, 0);
        let grid = frames[2].config().picture().grid.as_ref().unwrap();
        assert_eq!(grid.pps_loop_filter_across_slices_enabled_flag, Some(true));
        assert_ne!(grid.pps_loop_filter_across_tiles_enabled_flag, Some(false));
        let mut support = DecodeSupport::default();
        let mut order = VvcOutputOrder::default();
        let mut plain = Decoder::default();
        let mut tiny = Decoder::with_block_maps(1);
        let mut mapped = Decoder::with_block_maps(256 * 1024);
        let mut pictures = Vec::new();
        assert_eq!(frames.len(), digests.len());
        for (i, (au, digest)) in frames.iter().zip(digests).enumerate() {
            support
                .advance(au, &order.observe(au, ()).unwrap())
                .unwrap();
            let pic = mapped.decode(au).unwrap().unwrap();
            let limited = tiny.decode(au).unwrap().unwrap();
            let normal = plain.decode(au).unwrap().unwrap();
            assert_eq!(super::native_sha256(&pic), digest);
            for component in 0..3 {
                assert!(pic.rows(component).eq(normal.rows(component)));
                assert!(pic.rows(component).eq(limited.rows(component)));
            }
            if i != 0 {
                assert_eq!(limited.block_map(), Err(BlockMapError::BudgetExceeded));
            }
            pictures.push(pic);
        }
        assert_eq!(trace_digest(&pictures[1..], true), trace);
        if stream == RPR_FILTERED_STRIPS {
            // Break the first subset of the centre strip after the upper
            // strip has already contributed its motion and filter records.
            changed[1656] ^= 1;
            check_bad_units(
                &frames,
                &without_suffix_sei_from(&changed, 0),
                2,
                "VVC slice 1, CABAC subset 0 at slice data RBSP byte 0, local CTU row 0",
                Some("byte_alignment_bit_equal_to_one"),
            );
        }
    }
}

// VTM 24.0, RPR_FILTERED_STRIPS / COLUMNS above extended to six
// pictures with TMVPMode=1. At POC 2 ColPic is intra. At POC 4
// each slice selects the B picture at POC 2. Both formats use
// independent 1+2+1 CTU regions with partial final rows and columns.
const RPR_TMVP_STRIPS: &[u8] = include_bytes!("../vtm-rpr-tmvp-strips.vvc");
const RPR_TMVP_COLUMNS: &[u8] = include_bytes!("../vtm-act-rpr-tmvp-columns.vvc");

#[test]
fn resampled_slices_use_stored_motion_for_tmvp() {
    for (stream, wpp, trace, hashes) in [
        (
            RPR_TMVP_STRIPS,
            true,
            "6c764ff924f08b6cdca9acadd18989f165656cf827738658f05fb7b9ce2bc3f0",
            [
                "fed689fe11136f1c13eba9079a26505990b0d6cd2c50a62f900ed677e159a98f",
                "71f58fa8f939275f5af76d0d3745f20a47b322494fbafc64a1721306a2a08f1b",
                "1f9fbb550970826f59e536da6407f34b2c9a89285600c065c2569fa5d70a5afe",
                "e541f33c3c668f225161d34346704c44ff80e80118c1be58d1df0e452cb7b5b9",
                "ef44690cb48953c8b8974b5af4560373e46a6da92cc882b666287408089a7563",
                "1aefe7ae2fe31d926891951d02f8a2ffa5b39907ec7b0f1e0c38b11742e9ea60",
            ],
        ),
        (
            RPR_TMVP_COLUMNS,
            false,
            "ba5d89991f021c0fb7bb06207390d7454bafb2d203cbb533f49cefceb7a5a7ce",
            [
                "61a05c53f97b0e858841490fa9a4df6b83224b18b9988ec41e2c8ee441c8a6c6",
                "15705c970ea5247baeb3c94a326a5bafb5f95866cd484233ec14954ad6023d82",
                "d9d292921b2042b2421be7715a3c46272d9faecc65958d905e9e87eedeeb2b0c",
                "a0fdb1bbb36221a5bf7a79dc3fa925dfbcb3981bc1cf943679f5af86ac621a31",
                "06cae04159b9a5ed2ccf95075659b277c485a1ee74e49dc50170e1d96e022591",
                "cd6cf46d98dc909942e53796cd7194a7e0e4087d2bc54248c14182fb0a9871c3",
            ],
        ),
    ] {
        let pictures = check_rows(stream, &[], trace, hashes);
        let frames = assemble(stream);
        let producer = &frames[2];
        let consumer = &frames[4];
        let format = consumer.config().sequence().prefix.sample_format.unwrap();
        assert_eq!(format.sps_entropy_coding_sync_enabled_flag, wpp);
        for au in [producer, consumer] {
            assert_eq!(au.slices().len(), 3);
            assert!(
                au.slices()
                    .iter()
                    .all(|s| s.collocated_reference(au.picture_header()) == Some((1, 1)))
            );
        }
        // A replay may first request a map after both reference pictures.
        let mut replay = Decoder::with_block_maps(256 * 1024);
        for (i, au) in without_suffix_sei_from(stream, 0).iter().enumerate() {
            let picture = if i == 4 {
                let pic = replay.decode(au).unwrap().unwrap();
                assert_eq!(pic.block_map(), pictures[i].block_map());
                pic
            } else {
                replay.decode_without_block_map(au).unwrap().unwrap()
            };
            assert_eq!(super::native_sha256(&picture), hashes[i]);
        }
    }
}

#[test]
fn tmvp_uses_slice_local_pocs_for_both_the_producer_and_the_consumer() {
    // VTM 24.0 controls with identical CABAC bytes. Reverse L0 in
    // the middle column at POCs 2 and 4. The latter now signals
    // L0[0] for ColPic while each neighbour still uses L1[1].
    let mut bytes = RPR_TMVP_COLUMNS.to_vec();
    bytes[1885..1890].copy_from_slice(&[0x33, 0x59, 0xfd, 0x29, 0x2e]);
    bytes[2471..2476].copy_from_slice(&[0x33, 0x59, 0xfd, 0x2e, 0xb8]);
    for (enabled, vectors, digest) in [
        (
            true,
            [[128, 48], [192, 128]],
            "0976439611c04841df5cca1b6414c3e3a37c3b7a1841da516ac301ebeadcc174",
        ),
        (
            false,
            [[32, -16], [0, 0]],
            "90aa9212b072062416a8e246ce9140682ef200607799e9558b79303d8ec4a3e8",
        ),
    ] {
        if !enabled {
            // Clear ph_temporal_mvp_enabled_flag, remove all three
            // collocated selectors and restore SH byte_alignment().
            bytes[2371] &= !2;
            bytes[2381..2383].copy_from_slice(&[0xab, 0x80]);
            bytes[2474..2476].copy_from_slice(&[0x2a, 0xe0]);
            bytes[2639..2641].copy_from_slice(&[0xab, 0x80]);
        }
        let mut order = VvcOutputOrder::default();
        let mut support = DecodeSupport::default();
        let mut decoder = Decoder::with_block_maps(256 * 1024);
        let mut hash = Sha256::new();
        for (i, au) in without_suffix_sei_from(&bytes, 0).iter().enumerate() {
            let batch = order.observe(au, i).unwrap();
            if i == 2 {
                assert!(
                    batch
                        .references
                        .iter()
                        .map(|r| r.lists[0][1].source.poc())
                        .eq([Some(0), Some(1), Some(0)])
                );
            }
            if i == 4 && enabled {
                let slots = au
                    .slices()
                    .iter()
                    .map(|s| s.collocated_reference(au.picture_header()));
                assert!(slots.eq([Some((1, 1)), Some((0, 0)), Some((1, 1))]));
                assert!(
                    batch
                        .references
                        .iter()
                        .all(|r| r.collocated.unwrap().poc() == Some(2))
                );
                let mut wrong = batch.clone();
                wrong.references[1].collocated = Some(batch.references[1].lists[0][1].source);
                let mut invalid = support;
                assert!(matches!(
                    invalid.advance(au, &wrong),
                    Err(DecodeError::MissingReference)
                ));
            }
            support.advance(au, &batch).unwrap();
            let pic = decoder.decode(au).unwrap().unwrap();
            if i == 2 {
                super::assert_motion(&pic, (48, 16), 1, 1, [96, 64]);
            }
            if i == 4 {
                // §§8.5.2.11–12. Centre (48,16) in slice 1 has td=1.
                // L0 keeps its vector and adds MVD. L1 doubles it (tb=2).
                let unit = pic.block_map().unwrap().at(32, 0).unwrap();
                assert_eq!(unit.slice_index, 1);
                let super::InterMotion::Translational([Some(l0), Some(l1)]) = unit.motion else {
                    panic!("expected bidirectional motion")
                };
                for ((v, poc), expected) in [(l0, 3), (l1, 2)].into_iter().zip(vectors) {
                    assert_eq!((v.ref_idx, v.reference.poc()), (1, Some(poc)));
                    assert_eq!([v.dx_16, v.dy_16], expected);
                }
            }
            for c in 0..3 {
                for sample in pic.rows(c).flatten() {
                    hash.update(sample.to_le_bytes());
                }
            }
        }
        assert_eq!(format!("{:x}", hash.finalize()), digest);
    }
}

#[test]
fn cross_slice_deblocking_compares_the_actual_pictures_selected_by_each_list() {
    // VTM 24.0 controls. Open the PPS filter edges and reverse
    // the middle slice's L0 at POC 2, then both lists at POC 4.
    // L0[0] still selects POC 2 for TMVP. No CABAC bytes change.
    for (stream, switches, headers, p, dbf, digests) in [
        (
            RPR_TMVP_STRIPS,
            &[(88, 0x08)][..],
            [
                (1481, [0x33, 0x59, 0xfd, 0x21, 0x2e]),
                (2285, [0x33, 0x59, 0xad, 0x49, 0xae]),
            ],
            (32, 31),
            (91, [0x40, 0x40]),
            [
                "dfefaefd9cad97ec8536f1cd1c86aca068967cd65fcdf9edf53a5fa832753a1f",
                "3479cd9ec5de8529d24a39afdf81240cedc5a367ba987b1a400d194aa3817885",
            ],
        ),
        (
            RPR_TMVP_COLUMNS,
            &[(84, 0x20), (85, 0x04)],
            [
                (1885, [0x33, 0x59, 0xfd, 0x29, 0x2e]),
                (2471, [0x33, 0x59, 0xad, 0x4b, 0xae]),
            ],
            (31, 32),
            (88, [0xa0, 0x20]),
            [
                "831348c8ffa1dbdebf816c475ef6e7e63e6afae4da30f6917b218b1a81b482ca",
                "d137d167c0e90efd33dc4813a177ac2ea556f10d0367ab42ced2ee86274f0a25",
            ],
        ),
    ] {
        let mut bytes = stream.to_vec();
        for &(offset, flag) in switches {
            bytes[offset] |= flag;
        }
        for (offset, sh) in headers {
            bytes[offset..offset + sh.len()].copy_from_slice(&sh);
        }

        for (disabled, digest) in [false, true].into_iter().zip(digests) {
            if disabled {
                // In PPS 0 disable deblocking, omit beta/tC and realign.
                // The single-slice half-resolution pictures retain PPS 3.
                bytes.splice(dbf.0..dbf.0 + 3, dbf.1);
            }
            let frames = without_suffix_sei_from(&bytes, 0);
            let au = &frames[4];
            assert_eq!(
                au.config().picture().pps_deblocking_filter_disabled_flag,
                Some(disabled)
            );
            assert!(
                au.slices()
                    .iter()
                    .all(|sh| sh.controls.sh_sao_luma_used_flag == Some(true))
            );
            let pics = check_crossing_references(&frames, digest);
            let pic = &pics[4];
            let grid = au.config().picture().grid.as_ref().unwrap();
            assert_eq!(grid.pps_loop_filter_across_slices_enabled_flag, Some(true));
            assert_ne!(grid.pps_loop_filter_across_tiles_enabled_flag, Some(false));
            // §8.8.3.5. Same slots and vectors across the seam, but
            // different pictures. The horizontal case has Cbf_Y=0
            // on both sides. The VTM luma at (40,29) goes from
            // 343 to 363 with DBF and takes no further SAO offset.
            let map = pic.block_map().unwrap();
            for ((x, y), slice, poc) in [(p, 0, 2), ((32, 32), 1, 3)] {
                let unit = map.at(x, y).unwrap();
                assert_eq!(unit.slice_index, slice);
                let super::InterMotion::Translational([Some(a), Some(b)]) = unit.motion else {
                    panic!("expected bidirectional motion")
                };
                for (mv, expected) in [(a, [128, 48]), (b, [96, 64])] {
                    assert_eq!((mv.ref_idx, mv.reference.poc()), (1, Some(poc)));
                    assert_eq!([mv.dx_16, mv.dy_16], expected);
                }
            }
            if !disabled && stream == RPR_TMVP_STRIPS {
                assert_eq!(pic.rows(0).nth(29).unwrap()[40], 363);
            }
        }
    }
}

fn check_crossing_references(frames: &[VvcAccessUnit], digest: &str) -> Vec<super::Picture> {
    let mut order = VvcOutputOrder::default();
    let mut support = DecodeSupport::default();
    let mut plain = Decoder::default();
    let mut mapped = Decoder::with_block_maps(256 * 1024);
    let mut hash = Sha256::new();
    let mut pictures = Vec::new();
    for au in frames {
        support
            .advance(au, &order.observe(au, ()).unwrap())
            .unwrap();
        let expected = plain.decode(au).unwrap().unwrap();
        let pic = mapped.decode(au).unwrap().unwrap();
        for c in 0..3 {
            assert!(pic.rows(c).eq(expected.rows(c)));
            for sample in pic.rows(c).flatten() {
                hash.update(sample.to_le_bytes());
            }
        }
        pictures.push(pic);
    }
    assert_eq!(format!("{:x}", hash.finalize()), digest);
    pictures
}

#[test]
fn crossing_permission_without_filters_still_uses_slice_local_references() {
    // Same VTM 24.0 source. No WPP, DBF, SAO or ALF. Reverse only
    // L1 in the middle strip or L0 in the middle column at POC 2.
    for (stream, switches, sh, poc, digest) in [
        (
            RPR_UNEVEN_STRIPS,
            &[(88, 0x08)][..],
            [0x33, 0xf6, 0xb5, 0x23, 0x80],
            1,
            "811fe528fa56c7d500c59db6b01f358e17888d06b95fb84f23186671416f586d",
        ),
        (
            RPR_UNEVEN_COLUMNS,
            &[(84, 0x20), (85, 0x04)],
            [0x33, 0x59, 0xfd, 0x23, 0x80],
            0,
            "60f64e40762ccde188c49a2f7d70daf234d1ff6f92eb5b6b3514cf6be6bd82cc",
        ),
    ] {
        let mut bytes = stream.to_vec();
        for &(offset, flag) in switches {
            bytes[offset] |= flag;
        }
        bytes.splice(342..346, sh);
        let frames = without_suffix_sei_from(&bytes, 0);
        let pics = check_crossing_references(&frames, digest);
        let cu = pics[2].block_map().unwrap().at(32, 32).unwrap();
        let super::InterMotion::Translational([Some(a), Some(b)]) = cu.motion else {
            panic!("expected bidirectional motion")
        };
        assert_eq!((a.ref_idx, b.ref_idx), (0, 1));
        assert_eq!(
            (a.reference.poc(), b.reference.poc()),
            (Some(poc), Some(poc))
        );
        if stream == RPR_UNEVEN_COLUMNS {
            // The SPS permits RPR. Simulate a batch with no actual scaling.
            // The walker now resolves a slot using the list of its producing CTU.
            let mut order = VvcOutputOrder::default();
            let mut support = DecodeSupport::default();
            for au in &frames[..2] {
                support
                    .advance(au, &order.observe(au, ()).unwrap())
                    .unwrap();
            }
            let mut batch = order.observe(&frames[2], ()).unwrap();
            let native = batch.references[0].lists[0][1].scale.unwrap();
            assert!(!native.constraints_active);
            for entry in batch
                .references
                .iter_mut()
                .flat_map(|r| r.lists.iter_mut().flatten())
            {
                entry.scale = Some(native);
            }
            support.advance(&frames[2], &batch).unwrap();
        }
    }
}

#[test]
fn sao_only_tmvp_still_requires_an_unscaled_collocated_picture() {
    // Same middle-column lists as the SAO-only VTM control. At
    // POC 4, disabling TMVP removes the temporal contribution to
    // both active vectors. Selecting the smaller POC 3 is invalid.
    let mut bytes = RPR_TMVP_COLUMNS.to_vec();
    bytes[84] |= 0x20;
    bytes[85] |= 0x04;
    bytes[1885..1890].copy_from_slice(&[0x33, 0x59, 0xfd, 0x29, 0x2e]);
    bytes.splice(88..91, [0xa0, 0x20]);
    let mut invalid = bytes.clone();
    invalid.splice(2470..2475, [0x33, 0x59, 0xad, 0x4b, 0x4b, 0x80]);
    check_bad_colpic(
        &without_suffix_sei_from(&invalid, 0),
        RPR_TMVP_COLUMNS,
        "incompatible collocated reference geometry",
    );

    bytes[2370] &= !2;
    bytes[2380..2382].copy_from_slice(&[0xab, 0x80]);
    bytes[2470..2475].copy_from_slice(&[0x33, 0x59, 0xad, 0x4a, 0xb8]);
    bytes[2638..2640].copy_from_slice(&[0xab, 0x80]);
    let frames = without_suffix_sei_from(&bytes, 0);
    assert_eq!(
        frames[4].picture_header().ph_temporal_mvp_enabled_flag,
        Some(false)
    );
    let pics = check_crossing_references(
        &frames,
        "4db43b7181e8ef35e6312aa68ef8335a61cfcc21e0b34bdcdfb6f8bd2e89bf08",
    );
    let unit = pics[4].block_map().unwrap().at(32, 32).unwrap();
    let super::InterMotion::Translational([Some(a), Some(b)]) = unit.motion else {
        panic!("expected bidirectional motion")
    };
    assert_eq!([a.dx_16, a.dy_16, b.dx_16, b.dy_16], [32, -16, 0, 0]);
}

// VTM 24.0, 112×112 moving 4:2:0 ramps, CTU32, GOPSize=2, QP=32.
// One tile, 1+2+1 rows, DBF and SAO across strips. No RPR or WPP.
const NATIVE_TMVP_STRIPS: &[u8] = include_bytes!("../vtm-native-tmvp-strips.vvc");

fn reordered_strips() -> Vec<u8> {
    // Preserve CABAC. Reverse L0 in the middle strip at POC 2 and
    // both lists at POC 4. At POC 4 its L0[1] and the neighbouring
    // L1[0] slots still identify the same ColPic.
    let mut bytes = NATIVE_TMVP_STRIPS.to_vec();
    bytes[1725..1730].copy_from_slice(&[0x33, 0x59, 0xfd, 0x22, 0xb8]);
    bytes.splice(2655..2660, [0x33, 0x59, 0xad, 0x49, 0x4b, 0x80]);
    bytes
}

#[test]
fn native_tmvp_exports_reference_pocs_from_each_producing_strip() {
    let bytes = reordered_strips();
    let frames = without_suffix_sei_from(&bytes, 2);
    let au = &frames[4];
    assert!(
        !au.config()
            .sequence()
            .prefix
            .sps_ref_pic_resampling_enabled_flag
    );
    assert!(
        au.slices()
            .iter()
            .map(|sh| sh.collocated_reference(au.picture_header()))
            .eq([Some((1, 0)), Some((0, 1)), Some((1, 0))])
    );
    let pictures = check_crossing_references(
        &frames,
        "8d6d4157ad1dbebd6c8c3529886d35e378de1364e342d64994427a440efbea54",
    );
    // VTM D_BLOCK_STATISTICS_ALL. The same indices resolve to
    // different pictures above and below y=32, in both lists at POC 4.
    for (poc, y, refs, vectors) in [
        (2, 31, [1, 1], [[80, 16], [48, 32]]),
        (2, 32, [0, 1], [[64, 80], [48, 32]]),
        (4, 31, [3, 3], [[144, -16], [48, 32]]),
        (4, 32, [2, 2], [[160, 32], [96, 64]]),
    ] {
        let cu = pictures[poc].block_map().unwrap().at(32, y).unwrap();
        let super::InterMotion::Translational([Some(a), Some(b)]) = cu.motion else {
            panic!("expected bidirectional motion")
        };
        for ((mv, target), vector) in [a, b].into_iter().zip(refs).zip(vectors) {
            assert_eq!((mv.ref_idx, mv.reference.poc()), (0, Some(target)));
            assert_eq!([mv.dx_16, mv.dy_16], vector);
        }
    }

    // Replay from IDR without observing the producer or its first
    // consumer. Start collecting motion only at POC 4.
    for budget in [0, 256 * 1024] {
        let mut decoder = Decoder::with_block_maps(budget);
        for (i, au) in frames.iter().enumerate() {
            let pic = if i == 4 {
                let pic = decoder.decode(au).unwrap().unwrap();
                if budget == 0 {
                    assert_eq!(pic.block_map(), Err(BlockMapError::BudgetExceeded));
                } else {
                    assert_eq!(pic.block_map(), pictures[i].block_map());
                }
                pic
            } else {
                decoder.decode_without_block_map(au).unwrap().unwrap()
            };
            for c in 0..3 {
                assert!(pic.rows(c).eq(pictures[i].rows(c)));
            }
        }
    }

    // Remove TMVP only at POC 3. Clear the PH bit and omit all
    // three SH selectors. VTM first differs at POC 3.
    let mut disabled = bytes;
    disabled[2177] &= !2;
    for offset in [2428, 2228, 2188] {
        disabled.splice(offset..offset + 2, [0x6e]);
    }
    let control = check_crossing_references(
        &without_suffix_sei_from(&disabled, 2),
        "04062c15d570035db14995044ef6f2c7e90bc5c8e4e9dbdbf88931dcf466998d",
    );
    for c in 0..3 {
        assert!(pictures[2].rows(c).eq(control[2].rows(c)));
        assert!(pictures[3].rows(c).ne(control[3].rows(c)));
    }
}

#[test]
fn native_tmvp_rejects_a_conflicting_colpic_or_broken_strip_before_commit() {
    let bytes = reordered_strips();
    let frames = without_suffix_sei_from(&bytes, 2);
    // A missing binding cannot turn off the signalled TMVP path.
    let mut order = VvcOutputOrder::default();
    let mut support = DecodeSupport::default();
    for au in &frames[..2] {
        support
            .advance(au, &order.observe(au, ()).unwrap())
            .unwrap();
    }
    let mut missing = order.observe(&frames[2], ()).unwrap();
    missing.references[0].collocated = None;
    assert!(matches!(
        support.advance(&frames[2], &missing),
        Err(DecodeError::MissingReference)
    ));

    // §7.4.8. Selecting L0[0] changes the middle strip's ColPic to POC 2.
    let mut invalid = bytes.clone();
    invalid.splice(2659..2661, [0xae]);
    check_bad_colpic(
        &without_suffix_sei_from(&invalid, 2),
        NATIVE_TMVP_STRIPS,
        "different collocated pictures across slices",
    );
    // VTM 24.0 rejects each of these changes in BinDecoder::finish.
    for (poc, edit, offset) in [(2, 2052, 322), (4, 2908, 247)] {
        let mut broken = bytes.clone();
        broken[edit] ^= 1;
        check_bad_units(
            &frames,
            &without_suffix_sei_from(&broken, 2),
            poc,
            &format!("VVC slice 1, CABAC end in slice data RBSP byte {offset}"),
            Some("rbsp_alignment_zero_bit"),
        );
    }
}

// VTM 24.0, 112×112 4:4:4/10, one WPP slice per tile (1+2+1 CTU
// columns). The middle SH reverses both lists at POC 4. POC 2 becomes
// long-term in every slice. The last picture uses POC 4 as ColPic.
// Hashes were generated from DecoderApp samples after editing the RPLs.
const LT_ST_COLUMNS: &[u8] = include_bytes!("../vtm-lt-st-wpp.vvc");

#[test]
fn wpp_columns_bind_long_term_motion_to_the_producing_slice() {
    use super::{
        InterMotion,
        VvcReferenceTarget::{LongTerm, LongTermLsb, ShortTerm},
    };
    let frames = assemble(LT_ST_COLUMNS);
    let pictures = check_crossing_references(
        &frames,
        "becf0223f9e1f747929cbcf2e2ed4d6c513c01642a0956d2f1dd6686e5797f82",
    );
    let mut order = VvcOutputOrder::default();
    for (au, pic) in frames.iter().zip(&pictures) {
        assert!(pic.hash_checks().eq([HashCheck::Compared {
            method: HashMethod::Md5,
            y: true,
            chroma: Some([true, true]),
        }]));
        let batch = order.observe(au, ()).unwrap();
        if batch.poc == 4 {
            for (i, refs) in batch.references.iter().enumerate() {
                let pair = if i == 1 {
                    [LongTerm(2), ShortTerm(3)]
                } else {
                    [ShortTerm(3), LongTerm(2)]
                };
                for list in &refs.lists {
                    assert!(list.iter().filter(|r| r.active).map(|r| r.target).eq(pair));
                }
            }
        } else if batch.poc == 5 {
            for refs in &batch.references {
                assert_eq!(refs.collocated.unwrap().poc(), Some(4));
                assert_eq!(refs.lists[0][1].target, LongTermLsb(2));
            }
        }
    }
    // D_BLOCK_STATISTICS_ALL MotionBufL0/L1 in sixteenths. At y=32
    // slot 0 in both lists changes from ST to LT and back across columns.
    let map = pictures[4].block_map().unwrap();
    for (x, slice, address, poc, vectors) in [
        (31, 0, 4, 3, [[48, 32], [48, 32]]),
        (32, 1, 5, 2, [[0, 0], [0, 0]]),
        (96, 2, 7, 3, [[-976, 544], [-848, 480]]),
    ] {
        let cu = map.at(x, 32).unwrap();
        assert_eq!((cu.slice_index, cu.ctu_address), (slice, address));
        let InterMotion::Translational([Some(a), Some(b)]) = cu.motion else {
            panic!("expected bidirectional motion")
        };
        for (mv, expected) in [a, b].into_iter().zip(vectors) {
            assert_eq!((mv.ref_idx, mv.reference.poc()), (0, Some(poc)));
            assert_eq!([mv.dx_16, mv.dy_16], expected);
        }
    }
    let next = pictures[5].block_map().unwrap().at(32, 64).unwrap();
    let InterMotion::Translational([Some(a), Some(b)]) = next.motion else {
        panic!("expected bidirectional motion")
    };
    assert_eq!((next.slice_index, next.ctu_address), (1, 9));
    assert_eq!(
        (a.ref_idx, a.reference.poc(), a.dx_16, a.dy_16),
        (1, Some(2), 48, -16)
    );
    assert_eq!(
        (b.ref_idx, b.reference.poc(), b.dx_16, b.dy_16),
        (0, Some(4), 0, 48)
    );
}

#[test]
fn one_slice_cannot_remark_a_long_term_picture_as_short_term() {
    // §8.3.2. Encode [ST2, ST3] in both lists only in the middle SH at
    // POC 4. Same POCs, ColPic and CABAC, different marking for POC 2.
    let mut bytes = LT_ST_COLUMNS.to_vec();
    bytes.splice(
        2859..2869,
        [0x33, 0xae, 0x75, 0xd4, 0xb4, 0xb2, 0xea, 0xbe, 0x80],
    );
    check_bad_colpic(
        &assemble(&bytes),
        LT_ST_COLUMNS,
        "different reference sets across slices",
    );
}

#[test]
fn tmvp_rejects_a_scaled_colpic_before_publishing_any_slice() {
    // §7.4.8 forbids POC 3 (56x56) as ColPic for POC 4 (112x112).
    // Change only the middle SH to L1[0] and restore its alignment.
    let mut bytes = RPR_TMVP_COLUMNS.to_vec();
    bytes[2474..2476].copy_from_slice(&[0xaa, 0xe0]);
    check_bad_colpic(
        &assemble(&bytes),
        RPR_TMVP_COLUMNS,
        "incompatible collocated reference geometry",
    );
}

fn check_bad_colpic(frames: &[VvcAccessUnit], restart: &[u8], expected: &str) {
    for mut decoder in [
        Decoder::default(),
        Decoder::with_block_maps(1),
        Decoder::with_block_maps(256 * 1024),
    ] {
        for au in &frames[..4] {
            decoder.decode_without_block_map(au).unwrap().unwrap();
        }
        assert!(matches!(
            decoder.decode(&frames[4]),
            Err(DecodeError::Syntax(super::VvcCodecError::InvalidPicture { reason })) if reason == expected
        ));
        assert!(matches!(
            decoder.decode(&frames[5]),
            Err(DecodeError::MissingReference)
        ));
        for au in assemble(restart) {
            let pic = decoder.decode(&au).unwrap().unwrap();
            assert!(pic.hash_checks().eq([HashCheck::Compared {
                method: HashMethod::Md5,
                y: true,
                chroma: Some([true, true])
            }]));
        }
    }
}

#[test]
fn a_bad_resampled_slice_cannot_supply_the_next_picture() {
    // VTM rejects each edited byte in BinDecoder::finish.
    for (slice, edit) in [(0, 304), (1, 320)] {
        check_termination(
            RPR_COLUMNS,
            2,
            edit,
            &format!(
                "VVC slice {slice}, CABAC subset 0 at slice data RBSP byte 0, local CTU row 0"
            ),
            "byte_alignment_bit_equal_to_zero",
        );
    }
    let zero = "rbsp_alignment_zero_bit";
    let stop = "rbsp_stop_one_bit";
    check_termination(
        RPR_FILTERED_STRIPS,
        2,
        1656,
        "VVC slice 1, CABAC subset 0 at slice data RBSP byte 0, local CTU row 0",
        "byte_alignment_bit_equal_to_one",
    );
    check_termination(
        RPR_FILTERED_COLUMNS,
        1,
        1753,
        "VVC CABAC subset 0 at slice data RBSP byte 0, local CTU row 1",
        zero,
    );
    for (stream, edit, slice, end, field) in [
        (RPR_COLUMNS, 322, 1, 4, zero),
        (RPR_STRIPS, 330, 1, 12, zero),
        (RPR_UNEVEN_COLUMNS, 352, 1, 6, zero),
        (RPR_UNEVEN_COLUMNS, 364, 2, 2, stop),
        (RPR_UNEVEN_STRIPS, 360, 1, 14, stop),
        (RPR_FILTERED_STRIPS, 1833, 1, 348, zero),
        (RPR_FILTERED_COLUMNS, 2136, 2, 101, zero),
        (RPR_ALF_COLUMNS, 3662, 1, 489, zero),
        (RPR_ALF_STRIPS, 4044, 1, 413, zero),
    ] {
        check_termination(
            stream,
            2,
            edit,
            &format!("VVC slice {slice}, CABAC end in slice data RBSP byte {end}"),
            field,
        );
    }
    // This edit fails earlier at VTM's DecSlice::decompressSlice.
    check_termination(
        RPR_UNEVEN_STRIPS,
        2,
        381,
        "VVC slice 2, CABAC subset 0 at slice data RBSP byte 0, local CTU row 0",
        "end_of_slice_one_bit",
    );
}

#[test]
fn low_delay_tiles_check_internal_wpp_alignment_and_the_slice_stop() {
    let stream = include_bytes!("../vtm-tile-refine-b.vvc");
    check_termination(
        stream,
        1,
        352,
        "VVC CABAC subset 2 at slice data RBSP byte 4, local CTU row 0",
        "byte_alignment_bit_equal_to_zero",
    );
    check_termination(
        stream,
        1,
        358,
        "VVC CABAC subset 5 at slice data RBSP byte 10, local CTU row 0",
        "rbsp_alignment_zero_bit",
    );
    check_termination(
        stream,
        2,
        445,
        "VVC CABAC subset 3 at slice data RBSP byte 9, local CTU row 1",
        "byte_alignment_bit_equal_to_one",
    );
}

#[test]
fn native_prediction_preserves_independent_tile_boundaries_with_and_without_capture() {
    // VTM 24.0 low-delay B, 144x144, 2x3 tiles, WPP, no cross-tile
    // filtering. BDOF and DMVR are enabled in both picture headers.
    let stream = include_bytes!("../vtm-tile-independent-refine-b.vvc");
    let frames = assemble(stream);
    let header = frames[1].picture_header();
    assert_eq!(header.ph_bdof_disabled_flag, Some(false));
    assert_eq!(header.ph_dmvr_disabled_flag, Some(false));
    assert_eq!(
        frames[1].slices()[0].controls.sh_entry_point_offset_minus1,
        [2, 1, 2, 1, 1]
    );
    verify(
        stream,
        true,
        "b87b50b4acacf901417fe241443c138dadffb2c2e7fe0d8418c0d04ae1ae4d4c",
    );
    let pictures = alongside(stream, 256 * 1024);
    assert_eq!(
        trace_digest(&pictures[1..], true),
        "9c77f272598d20eb1690544ec68298c8867272d3b474da1089491b2ee1624f2b"
    );
    check_termination(
        stream,
        1,
        492,
        "VVC CABAC subset 2 at slice data RBSP byte 5, local CTU row 0",
        "byte_alignment_bit_equal_to_zero",
    );
    check_termination(
        stream,
        1,
        498,
        "VVC CABAC subset 5 at slice data RBSP byte 12, local CTU row 0",
        "rbsp_alignment_zero_bit",
    );
}

fn check_termination(
    stream: &[u8],
    picture: usize,
    edit: usize,
    expected_location: &str,
    field: &str,
) {
    let mut damaged = stream.to_vec();
    damaged[edit] ^= 1;
    check_bad_tail(stream, &damaged, picture, expected_location, Some(field));
}

fn check_bad_tail(
    stream: &[u8],
    damaged: &[u8],
    picture: usize,
    expected_location: &str,
    field: Option<&str>,
) {
    let broken = assemble(damaged);
    let valid = assemble(stream);
    check_bad_units(&valid, &broken, picture, expected_location, field);
}

fn check_bad_units(
    valid: &[VvcAccessUnit],
    broken: &[VvcAccessUnit],
    picture: usize,
    expected_location: &str,
    field: Option<&str>,
) {
    let budget = 256 * 1024;
    for (limit, map) in [
        (None, true),
        (Some(1), true),
        (Some(budget), true),
        (Some(budget), false),
    ] {
        let new_decoder = || limit.map_or_else(Decoder::default, Decoder::with_block_maps);
        let mut decoder = new_decoder();
        for au in &broken[..picture] {
            decoder.decode_without_block_map(au).unwrap().unwrap();
        }
        let result = if map {
            decoder.decode(&broken[picture])
        } else {
            decoder.decode_without_block_map(&broken[picture])
        };
        let Err(DecodeError::Backend(error)) = result else {
            panic!("expected a bad slice tail");
        };
        assert_eq!(error.to_string(), expected_location);
        let cause = error.source().unwrap().downcast_ref::<DecodeError>();
        if let Some(field) = field {
            assert!(matches!(
                cause,
                Some(DecodeError::Syntax(codec_vvc::VvcCodecError::InvalidField { field: actual, .. })) if *actual == field
            ));
        } else {
            assert!(matches!(cause, Some(DecodeError::InconsistentPicture)));
        }
        if let Some(dependent) = broken.get(picture + 1).or_else(|| broken.get(1)) {
            assert!(matches!(
                decoder.decode(dependent),
                Err(DecodeError::MissingReference)
            ));
        }
        let expected = new_decoder().decode(&valid[0]).unwrap().unwrap();
        let recovered = decoder.decode(&valid[0]).unwrap().unwrap();
        assert_eq!(
            super::native_sha256(&recovered),
            super::native_sha256(&expected)
        );
        assert_eq!(recovered.block_map(), expected.block_map());
    }
}

#[test]
fn a_wpp_slice_cannot_borrow_its_trailing_bytes_from_the_next_slice() {
    // VTM accepts the escaped zero word before the second slice but
    // rejects any nonzero data after the first slice's aligned stop.
    let insert = |extra: &[u8]| [&COLUMNS[..2288], extra, &COLUMNS[2288..]].concat();
    verify(&insert(&[0, 0, 3]), true, COLUMNS_HASH);
    check_bad_tail(
        COLUMNS,
        &insert(&[0, 0, 3, 3]),
        0,
        "VVC slice 0, CABAC end in slice data RBSP byte 2131",
        None,
    );
}

#[test]
fn refined_references_require_every_cabac_subset_to_finish() {
    // POC 2 in the second stream supplies TMVP to
    // two later pictures. VTM rejects each edit in BinDecoder::finish.
    let stream = include_bytes!("../vtm-tile-symmetric-refine-b.vvc");
    let temporal = include_bytes!("../vtm-tile-refined-tmvp-b.vvc");
    for (bytes, edits) in [
        (&stream[..], [(1200, 0), (1206, 5), (1212, 11)]),
        (&temporal[..], [(1605, 0), (1661, 40), (1704, 96)]),
    ] {
        for (index, (edit, start)) in edits.into_iter().enumerate() {
            check_termination(
                bytes,
                2,
                edit,
                &format!(
                    "VVC CABAC subset {index} at slice data RBSP byte {start}, local CTU row 0"
                ),
                "byte_alignment_bit_equal_to_zero",
            );
        }
    }
    // VTM rejects this byte after the final slice in remaining_bytes.
    let extra = [&stream[..1218], &[1], &stream[1218..]].concat();
    check_bad_tail(
        stream,
        &extra,
        2,
        "VVC CABAC subset 3 at slice data RBSP byte 17, local CTU row 0",
        None,
    );
}

#[test]
fn the_last_slice_does_not_redefine_earlier_reference_slots() {
    // VTM 24.0 re-decodes of ROWS without the original suffix DPHs.
    // Replace the bottom slice header at POC 2, leaving CABAC unchanged.
    let replace = |header: &[u8]| {
        [
            &ROWS[..4445],
            &ROWS[4503..4636],
            &ROWS[4694..4878],
            header,
            &ROWS[4883..5069],
        ]
        .concat()
    };
    // L0 = [1, 0] on top, active prefix [1] on the bottom. Compatible
    // targets permit picture-wide filtering with the longer list.
    let shorter = replace(&[0x55, 0x3d, 0x45, 0x96, 0x5e]);
    let p2 = &assemble(&shorter)[2];
    assert_eq!(p2.slices()[0].active_counts(), [2, 0]);
    assert_eq!(p2.slices()[1].active_counts(), [1, 0]);
    verify(&shorter, false, ROWS_HASH);

    // An explicit bottom L0 = [0, 1] reverses the targets. The common
    // filter cannot resolve both slices with a single picture-wide RPL.
    let mut reversed = replace(&[0x51, 0xad, 0x54, 0x59, 0x65, 0xe0]);
    // The two strips contribute resolved motion, including the
    // original POC on each side of the shared edge.
    verify(
        &reversed,
        false,
        "a60a77ae0755c5160659a300f92c91d114fd43908097a7aa505cec11c65d4391",
    );
    let pictures = alongside(&reversed, 256 * 1024);
    super::assert_motion(&pictures[2], (0, 0), 0, 1, [0, 0]);
    super::assert_motion(&pictures[2], (0, 64), 0, 0, [0, 0]);
    // Disable cross-slice filtering. Both slices use slot zero, but
    // their actual reference pictures differ.
    reversed[129] &= 0x7f;
    verify(
        &reversed,
        false,
        "39436aebd7ef3ee2770a57b1fdc37b71efcb1d4a4d797b10acf77b25b5e28fe5",
    );
    let pictures = alongside(&reversed, 256 * 1024);
    super::assert_motion(&pictures[2], (0, 0), 0, 1, [0, 0]);
    super::assert_motion(&pictures[2], (0, 64), 0, 0, [0, 0]);
}

#[test]
fn two_rectangles_preserve_the_first_slice_field_and_both_entry_points() {
    verify(ROWS, true, ROWS_HASH);
    verify(COLUMNS, true, COLUMNS_HASH);
    verify(
        FOUR,
        true,
        "fa11e82bab900d32f925247cab1ded21b7e92d30dd4c3d29f303f695f9333798",
    );
    for (source, expected, next) in [
        (ROWS, None, "slice[0].pps_num_exp_slices_in_tile"),
        (COLUMNS, None, "slice[0].pps_slice_width_in_tiles_minus1"),
        (FOUR, Some(true), "pps_tile_idx_delta_present_flag"),
    ] {
        let units = assemble(source);
        let cfg = units[0].config();
        let report =
            VvcPictureParameters::inspect_bytes_with(cfg.pps().payload().clone(), cfg.sequence());
        let pps = report.parsed.unwrap();
        assert_eq!(&pps, cfg.picture());
        let grid = pps.grid.unwrap();
        assert_eq!(grid.pps_tile_idx_delta_present_flag, expected);
        if expected == Some(true) {
            assert_eq!(grid.pps_tile_idx_delta_val, [Some(2), Some(-1), Some(2)]);
        } else {
            assert!(grid.pps_tile_idx_delta_val.is_empty());
        }
        assert_eq!(
            units[0].slices().len(),
            if expected.is_some() { 4 } else { 2 }
        );
        let count = report
            .tree
            .find_by_path("rbsp.tile_grid.pps_num_slices_in_pic_minus1")
            .unwrap();
        let field = report
            .tree
            .find_by_path(&format!("rbsp.tile_grid.{next}"))
            .unwrap();
        assert_eq!(count.span.end, field.span.start);
        assert_eq!(
            report.tree.node_at_bit(field.span.start),
            BitHit::Node(field.id)
        );
    }
    for (au, offsets) in assemble(COLUMNS)
        .iter()
        .zip([[1109, 1023], [28, 26], [63, 84]])
    {
        for (i, slice) in au.slices().iter().enumerate() {
            assert_eq!(slice.picture_address(), i as u32);
            assert_eq!(slice.controls.sh_entry_point_offset_minus1, [offsets[i]]);
        }
    }
}

#[test]
fn out_of_band_pps_uses_the_same_two_slice_layout_on_cold_replay() {
    let mut plain = Decoder::default();
    let mut observed = Decoder::with_block_maps(256 * 1024);
    let original = assemble(COLUMNS);
    let mut assembler = super::VvcAccessUnitAssembler::with_config(original[0].config().clone());
    let mut restored = Vec::new();
    for (nal, _) in original.iter().flat_map(VvcAccessUnit::units) {
        if !nal.header().nal_unit_type.is_parameter_set() {
            restored.extend(assembler.push(nal.clone(), ()).unwrap());
        }
    }
    restored.extend(assembler.finish().unwrap());
    assert_eq!(restored.len(), original.len());
    let mut pictures = Vec::new();
    for (au, external) in original.iter().zip(&restored) {
        assert_eq!(external.slices(), au.slices());
        let a = plain.decode(au).unwrap().unwrap();
        let b = observed.decode(external).unwrap().unwrap();
        for c in 0..3 {
            assert!(a.rows(c).eq(b.rows(c)));
        }
        pictures.push(b);
    }
    assert_eq!(
        trace_digest(&pictures, true),
        "bf4b30aae847b9b1ff13c38dec362edbf98c0db86002e1c38cad0bd6efc32e19"
    );
}

#[test]
fn reconstruct_crossing_strips_with_effective_slice_filters() {
    // In the bottom IDR slice omit the override of the identical
    // PPS [-2,0] offsets. VTM confirms the same pixels and all DPHs.
    let inherited = [&ROWS[..2286], &[0x43, 0x58], &ROWS[2290..]].concat();
    let au = &assemble(&inherited)[0];
    assert_eq!(
        au.slices()[0].controls.sh_deblocking_params_present_flag,
        Some(true)
    );
    assert_eq!(
        au.slices()[1].controls.sh_deblocking_params_present_flag,
        Some(false)
    );
    verify(&inherited, true, ROWS_HASH);

    // VTM 24.0 re-decoded the following IDRs without suffix hashes.
    // Only the bottom slice changes beta, including at the shared edge.
    let mut changed = ROWS[..4445].to_vec();
    changed[2287] ^= 1;
    let au = &assemble(&changed)[0];
    assert_eq!(au.slices()[1].controls.sh_luma_beta_offset_div2, Some(-3));
    check_strip(
        au,
        "8c393e4e0af67289db48d55faf0ba85eea570433cafced216495480c2a66072b",
    );

    // §8.8.3.1. The slice containing Q governs the seam. Disabling
    // the upper slice must not disable the first edge in the lower one.
    for (index, at, address, expected) in [
        (
            0,
            150,
            0x03,
            "7fae238695367841fef98c78d42e63f50e9c637219b6b59459f7d7ba3e097866",
        ),
        (
            1,
            2286,
            0x43,
            "693f45d75d3d9e35a7433fe4ce01a50898331032695666292d2d80fc98bf3d3c",
        ),
    ] {
        let stream = [&ROWS[..at], &[address, 0x7c], &ROWS[at + 4..4445]].concat();
        let au = &assemble(&stream)[0];
        assert_eq!(
            au.slices()[index]
                .controls
                .sh_deblocking_filter_disabled_flag,
            Some(true)
        );
        check_strip(au, expected);
    }

    // The VTM-decoded IDR combines the SAO=1 upper slice and the
    // original lower slice with both SAO flags set to zero.
    let sao = &assemble(include_bytes!("../vtm-sao-mixed.vvc"))[0];
    assert_eq!(sao.slices()[0].controls.sh_sao_luma_used_flag, Some(true));
    assert_eq!(sao.slices()[1].controls.sh_sao_luma_used_flag, Some(false));
    check_strip(
        sao,
        "80cc76544da47786b712fab63220acc0fcc8a49d9c6a02f361b0ea7ec98b0951",
    );

    // Swap the two equal-height strips and flip sh_slice_address. The
    // first slice no longer uses SAO, but the second still needs it.
    let input = include_bytes!("../vtm-sao-mixed.vvc");
    let (prefix, lower) = (145, 2291);
    let mut reversed = [&input[..prefix], &input[lower..], &input[prefix..lower]].concat();
    for start in [prefix, prefix + input.len() - lower] {
        reversed[start + 5] ^= 0x40;
    }
    let bottom = &assemble(&reversed)[0];
    assert_eq!(
        bottom.slices()[0].controls.sh_sao_luma_used_flag,
        Some(false)
    );
    assert_eq!(
        bottom.slices()[1].controls.sh_sao_luma_used_flag,
        Some(true)
    );
    check_strip(
        bottom,
        "014a52773895127e1159a3a5deb61e4b4848288d1251646091aedae21a49a459",
    );
}

#[test]
fn per_slice_offsets_preserve_wpp_and_combined_inter_intra_edges() {
    // VTM 24.0 encoder_lowdelay_P_vtm.cfg, 184x320 moving disc over
    // gradients, 8 -> 10 bits, QP 30, CTU 64. Split one tile into
    // 1/1/2/1 rows, WPP without entry offsets, SAO, dual intra tree.
    // Set all three SH beta offsets to -3 on strip 1 and remove DPH.
    // The P picture has a 16x4 CIIP leaf at (64,124) just above strip 2.
    let stream = include_bytes!("../vtm-strip-wpp.vvc");
    let units = assemble(stream);
    assert_eq!(units.len(), 2);
    let mut support = DecodeSupport::default();
    let mut order = VvcOutputOrder::default();
    let mut zero = Decoder::with_block_maps(0);
    let pictures = alongside(stream, 256 * 1024);
    // SHA-256 of each visible yuv420p10le picture from VTM DecoderApp.
    for ((au, picture), expected) in units.iter().zip(pictures).zip([
        "f184bc8bac1f83dd71c921aea32570066594fa36663c3c06f288c152d9adf3f4",
        "e0452c6df738f27f8c86d84ee030fe4df3ec80d43e47119e932caffd437d259b",
    ]) {
        assert!(
            au.config()
                .sequence()
                .prefix
                .sample_format
                .unwrap()
                .sps_entropy_coding_sync_enabled_flag
        );
        assert_eq!(au.slices().len(), 4);
        for (slice, beta) in au.slices().iter().zip([-2, -3, -2, -2]) {
            let controls = &slice.controls;
            assert_eq!(controls.sh_luma_beta_offset_div2, Some(beta));
            assert_eq!(controls.sh_cb_beta_offset_div2, Some(beta));
            assert_eq!(controls.sh_cr_beta_offset_div2, Some(beta));
        }
        support
            .advance(au, &order.observe(au, ()).unwrap())
            .unwrap();
        assert!(picture.block_map().is_ok());
        assert_eq!(super::native_sha256(&picture), expected);
        let other = zero.decode(au).unwrap().unwrap();
        assert_eq!(other.block_map(), Err(BlockMapError::BudgetExceeded));
        assert_eq!(super::native_sha256(&other), expected);
    }
}

fn check_strip(au: &VvcAccessUnit, expected: &str) {
    let batch = VvcOutputOrder::default().observe(au, ()).unwrap();
    DecodeSupport::default().advance(au, &batch).unwrap();
    for mut decoder in [
        Decoder::default(),
        Decoder::with_block_maps(0),
        Decoder::with_block_maps(256 * 1024),
    ] {
        let picture = decoder.decode(au).unwrap().unwrap();
        assert_eq!(super::native_sha256(&picture), expected);
    }
}

#[test]
fn warm_leading_pictures_filter_each_strip_and_cold_cra_skips_them() {
    // VTM 24.0 encoder_randomaccess_vtm_gop16.cfg, IntraPeriod=16,
    // ROWS geometry, same three synthetic inputs repeated six times.
    // POC 8 has only one override. POC 4 has two overrides of different
    // coded widths. Remove stale leading-picture hashes. VTM decodes
    // both the full stream and the independently verified cold suffix.
    let stream = include_bytes!("../vtm-slices-cra.vvc");
    let full = assemble(stream);
    let cold = assemble(&stream[5202..]);
    assert_eq!((full.len(), cold.len()), (18, 17));
    assert_eq!(cold[1].slices(), full[2].slices());
    assert_eq!(
        cold[1].slices()[0]
            .controls
            .sh_deblocking_params_present_flag,
        Some(false)
    );
    assert_eq!(
        cold[1].slices()[1].controls.sh_luma_beta_offset_div2,
        Some(-2)
    );
    assert_eq!(
        cold[2].slices()[1].controls.sh_luma_beta_offset_div2,
        Some(0)
    );
    let decoders = || [Decoder::default(), Decoder::with_block_maps(256 * 1024)];
    let mut order = VvcOutputOrder::default();
    let mut support = DecodeSupport::default();
    for au in &full {
        let batch = order.observe(au, ()).unwrap();
        assert!(!batch.skipped_rasl);
        support.advance(au, &batch).unwrap();
    }
    for mut decoder in decoders() {
        let mut pictures = full
            .iter()
            .map(|au| decoder.decode(au).unwrap().unwrap())
            .collect::<Vec<_>>();
        pictures.sort_by_key(|p| p.poc());
        let mut sum = Sha256::new();
        for (poc, picture) in pictures.iter().enumerate() {
            assert_eq!(picture.poc(), poc as i32);
            for channel in 0..3 {
                for &sample in picture.rows(channel).flatten() {
                    sum.update(sample.to_le_bytes());
                }
            }
        }
        assert_eq!(
            format!("{:x}", sum.finalize()),
            "cbbb09ddcb6093b70ee13c06ff74c0cbb873a6c666c31a067cdbcc3a3c76e27d"
        );
    }
    let mut order = VvcOutputOrder::default();
    let mut support = DecodeSupport::default();
    let mut replay = decoders();
    for (i, au) in cold.iter().enumerate() {
        let batch = order.observe(au, ()).unwrap();
        assert_eq!(batch.skipped_rasl, (1..=15).contains(&i));
        support.advance(au, &batch).unwrap();
        for decoder in &mut replay {
            let picture = decoder.decode(au).unwrap();
            if batch.skipped_rasl {
                assert!(picture.is_none());
            } else {
                let picture = picture.unwrap();
                let (poc, expected) = if i == 0 {
                    (
                        16,
                        "4a0b6e13c7a5d2fd7d72c68785a6f7c6c6dfebbcaa2ee5d113a2c65c16842fb8",
                    )
                } else {
                    (
                        17,
                        "8519b0fd85dfcfeabccceddecc1c619cfdf2f4528917f97d77f6b198ac980172",
                    )
                };
                assert_eq!(picture.poc(), poc);
                assert_eq!(super::native_sha256(&picture), expected);
            }
        }
    }
}

fn unsupported(au: &VvcAccessUnit, reason: &str) {
    let batch = VvcOutputOrder::default().observe(au, ()).unwrap();
    let matches = |e| matches!(e, DecodeError::Unsupported(message) if message == reason);
    assert!(
        DecodeSupport::default()
            .advance(au, &batch)
            .is_err_and(matches)
    );
    for mut decoder in [Decoder::default(), Decoder::with_block_maps(256 * 1024)] {
        assert!(decoder.decode(au).is_err_and(matches));
    }
}
