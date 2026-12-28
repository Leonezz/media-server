use super::{
    BlockMapError, DecodeError, DecodeSupport, Decoder, HashCheck, HashMethod, VvcAccessUnit,
    VvcOutputOrder, assemble,
    blocks::{alongside, trace_digest},
    deblocking::verify,
};
use codec_vvc::{access::VvcPictureParameters, decode::CodingUnit};
use sha2::{Digest, Sha256};
use wire_codec::{BitHit, WireInspectWith};

// Same synthetic source, low-delay settings and DPH as vtm-dbf-wpp.
// VTM 24.0 EnablePicPartitioning=1, EnablePictureHeaderInSliceHeader=0.
// ROWS splits one tile horizontally, RectSlicePositions="0 1 2 3".
// COLUMNS uses a tile per slice, RectSlicePositions="0 2 1 3", WPP
// and SH overrides of a disabled PPS. FOUR uses a tile per CTU with
// RectSlicePositions="0 0 2 2 1 1 3 3". Only COLUMNS uses WPP.
const ROWS: &[u8] = include_bytes!("../vtm-two-slices.vvc");
const COLUMNS: &[u8] = include_bytes!("../vtm-tiled-wpp.vvc");
const FOUR: &[u8] = include_bytes!("../vtm-four-slices.vvc");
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

#[test]
fn all_slice_leaves_and_reference_slots_match_vtm_in_decoding_order() {
    for (bytes, expected, pixels) in [
        (
            GRID,
            "3eff4c97ec833b804aca7f1f9ce63f8814d6660a4ea7945647cc01ec6076551b",
            "4f8cbd6888142fe42a5feb5facc8988bec1edde3739756ed7ae251006414dcc3",
        ),
        (
            EDGES,
            "066284343edc6caedd6dff82f8463fcdd437f4cdad1210f1c669fe53b5c4c338",
            "8729724b75ce7622c220ff5c92977d2ebaa007d632e393ba4d62b93995794ac6",
        ),
    ] {
        let pictures = alongside(bytes, 256 * 1024);
        assert_eq!(pictures.len(), 5);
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
fn exhausting_the_map_in_the_second_slice_preserves_both_reference_regions() {
    // The upper strip has 251 leaves, the whole IDR has 342.
    let mut small = Decoder::with_block_maps(4096 + 285 * size_of::<CodingUnit>());
    let mut plain = Decoder::default();
    for (i, au) in assemble(MIXED).iter().enumerate() {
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
    let mut order = VvcOutputOrder::default();
    let mut support = DecodeSupport::default();
    let mut decoders = [Decoder::default(), Decoder::with_block_maps(256 * 1024)];
    for (i, au) in assemble(&reversed).iter().enumerate() {
        let batch = order.observe(au, ()).unwrap();
        let unsupported = |e| matches!(e, DecodeError::Unsupported("per-slice reference lists"));
        if i == 2 {
            assert!(support.advance(au, &batch).is_err_and(unsupported));
            for decoder in &mut decoders {
                assert!(decoder.decode(au).is_err_and(unsupported));
            }
        } else {
            support.advance(au, &batch).unwrap();
            for decoder in &mut decoders {
                decoder.decode(au).unwrap().unwrap();
            }
        }
    }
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
    verify(
        COLUMNS,
        true,
        "3da3d55854c4dcc3deadbc4cb2fb8eca909b034b1f6130aa152139514e47e722",
    );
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
    for (au, external) in original.iter().zip(&restored) {
        assert_eq!(external.slices(), au.slices());
        let a = plain.decode(au).unwrap().unwrap();
        let b = observed.decode(external).unwrap().unwrap();
        for c in 0..3 {
            assert!(a.rows(c).eq(b.rows(c)));
        }
        assert!(matches!(b.block_map(), Err(BlockMapError::Unsupported(_))));
    }
}

#[test]
fn compare_effective_slice_filters_before_advertising_reconstruction() {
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

    // Changing the bottom beta to -3 makes the parameters incompatible
    // with the backend's single picture-wide deblocking pass.
    let mut changed = ROWS[..4445].to_vec();
    changed[2287] ^= 1;
    let au = &assemble(&changed)[0];
    assert_eq!(au.slices()[1].controls.sh_luma_beta_offset_div2, Some(-3));
    unsupported(au, "per-slice deblocking overrides");

    // The VTM-decoded IDR combines the SAO=1 upper slice and the
    // original lower slice with both SAO flags set to zero.
    let sao = &assemble(include_bytes!("../vtm-sao-mixed.vvc"))[0];
    assert_eq!(sao.slices()[0].controls.sh_sao_luma_used_flag, Some(true));
    assert_eq!(sao.slices()[1].controls.sh_sao_luma_used_flag, Some(false));
    unsupported(sao, "per-slice loop-filter parameters");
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

#[test]
fn only_decoded_slices_require_a_common_filter_pass() {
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
    let mut warm = decoders();
    for (i, au) in full.iter().take(3).enumerate() {
        let batch = order.observe(au, ()).unwrap();
        assert!(!batch.skipped_rasl);
        let unsupported = |e| {
            matches!(
                e,
                DecodeError::Unsupported("per-slice deblocking overrides")
            )
        };
        if i == 2 {
            assert!(support.advance(au, &batch).is_err_and(unsupported));
            for decoder in &mut warm {
                assert!(decoder.decode(au).is_err_and(unsupported));
            }
        } else {
            support.advance(au, &batch).unwrap();
            for decoder in &mut warm {
                decoder.decode(au).unwrap().unwrap();
            }
        }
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
