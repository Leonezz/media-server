use super::{
    BlockMapError, DecodeError, DecodeSupport, Decoder, VvcAccessUnit, VvcOutputOrder, assemble,
    deblocking::verify,
};
use codec_vvc::access::VvcPictureParameters;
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
