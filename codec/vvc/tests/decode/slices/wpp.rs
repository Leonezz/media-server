//! VTM 24.0, 10-bit 4:2:0, CTU 64, one tile per rectangular slice.
//! These use the same low-delay P configuration as COLUMNS. No SAO,
//! ALF or TMVP. Each WPP context handoff stays inside one VCL NAL.
use super::super::{assert_motion, native_sha256};
use super::{
    BlockMapError, COLUMNS, DecodeSupport, Decoder, VvcOutputOrder, alongside, assemble,
    check_bad_tail, check_termination, trace_digest, verify,
};

// 120x240 moving checkerboard and gradients. Each tile spans two
// rows with implicit offsets. Both the right and bottom CTUs are partial.
const MOTION: &[u8] = include_bytes!("../../vtm-wpp-slices-motion-p.vvc");
// 128x256 ramp, MaxTbSizeY=32, dual-tree intra, explicit offsets.
const TB32: &[u8] = include_bytes!("../../vtm-wpp-slices-tb32.vvc");
const BUDGET: usize = 256 * 1024;

#[test]
fn coded_motion_and_picture_wide_filters_survive_independent_cabac_restarts() {
    let pictures = alongside(MOTION, BUDGET);
    assert_eq!(
        trace_digest(&pictures, true),
        "686e1d99f674256120c6636c9bd859c4c16b34d528206c93f48e7eb2ec3f6754"
    );
    assert_motion(&pictures[1], (64, 4), 0, 0, [8, 32]);
    assert_motion(&pictures[2], (84, 208), 1, 0, [24, 48]);
    verify(
        MOTION,
        true,
        "1e79a0f31dff3f044c2083b2cd27c90cc9791ceec100bad71caab4f40f8b743d",
    );

    // Keep the actual DPB through a failed map allocation and an
    // unobserved reference picture before collecting the last map.
    let frames = assemble(MOTION);
    let mut tiny = Decoder::with_block_maps(1);
    let mut replay = Decoder::with_block_maps(BUDGET);
    for (i, frame) in frames.iter().enumerate() {
        assert_eq!(frame.slices().len(), 4);
        for slice in frame.slices() {
            assert!(slice.controls.sh_entry_point_offset_minus1.is_empty());
        }
        let small = tiny.decode(frame).unwrap().unwrap();
        assert_eq!(small.block_map(), Err(BlockMapError::BudgetExceeded));
        let restored = if i < 2 {
            replay.decode_without_block_map(frame)
        } else {
            replay.decode(frame)
        }
        .unwrap()
        .unwrap();
        for c in 0..3 {
            assert!(pictures[i].rows(c).eq(small.rows(c)));
            assert!(pictures[i].rows(c).eq(restored.rows(c)));
        }
        if i == 2 {
            assert_eq!(restored.block_map(), pictures[i].block_map());
        }
    }
}

#[test]
fn either_boundary_can_exclude_the_same_horizontal_and_vertical_edges() {
    // DecoderApp variants of the very same VCL data without stale
    // DPH. Both chroma planes differ on both sides of x=32 and y=64.
    let clear_hashes = [&MOTION[..7645], &MOTION[7703..8287], &MOTION[8345..9204]].concat();
    for (tiles, slices) in [(false, true), (true, false), (false, false)] {
        let mut data = clear_hashes.clone();
        if !tiles {
            data[124] &= !0x08;
        }
        if !slices {
            data[126] &= !0x10;
        }
        let frames = assemble(&data);
        let grid = frames[0].config().picture().grid.as_ref().unwrap();
        assert_eq!(grid.pps_loop_filter_across_tiles_enabled_flag, Some(tiles));
        assert_eq!(
            grid.pps_loop_filter_across_slices_enabled_flag,
            Some(slices)
        );
        verify(
            &data,
            false,
            "8b2857fe2d5d2f359dd9b193c477e8eec2d69bf3297fcdaef13c91961018a5d9",
        );
    }
}

#[test]
fn disabling_deblocking_does_not_change_dual_tree_transform_syntax() {
    // Retain both trees' 32x32 transform partitions when a luma
    // coding block spans the full CTU.
    let pictures = alongside(TB32, BUDGET);
    let map = pictures[0].block_map().unwrap();
    assert!(
        map.units()
            .iter()
            .any(|u| u.rect.width == 64 && u.rect.height == 64)
    );
    let trace = "b4f667edeb774fec36ae1a1ecb355308c1a5c02434e92824391d792affd5f623";
    assert_eq!(trace_digest(&pictures, true), trace);
    verify(
        TB32,
        true,
        "73b44cd16e1bbadabe89762def75632757fcd8dd207b5e31d597add11386ba77",
    );
    // VTM DeblockingFilterDisable=1 PPS. Omit the three stale DPHs.
    let disabled = [
        &TB32[..132],
        &[0x28, 0x08],
        &TB32[136..309],
        &TB32[367..428],
        &TB32[486..547],
    ]
    .concat();
    assert_eq!(
        assemble(&disabled)[0]
            .config()
            .picture()
            .pps_deblocking_filter_disabled_flag,
        Some(true)
    );
    verify(
        &disabled,
        false,
        "3f78a860503c43f0f9249e6c1caa258525265dd7aff04ac3b345c3b22ed6b053",
    );
    assert_eq!(trace_digest(&alongside(&disabled, BUDGET), true), trace);
}

#[test]
fn an_alignment_error_identifies_the_picture_slice_and_local_subset() {
    // All six COLUMNS edits preserve the decoded samples in the
    // old native path. VTM rejects every edit in BinDecoder::finish.
    let one = "byte_alignment_bit_equal_to_one";
    let zero = "byte_alignment_bit_equal_to_zero";
    for (stream, picture, slice, edit, field) in [
        (COLUMNS, 0, 0, 1265, one),
        (COLUMNS, 0, 1, 3324, zero),
        (COLUMNS, 1, 0, 4529, zero),
        (COLUMNS, 1, 1, 4594, zero),
        (COLUMNS, 2, 0, 4763, zero),
        (COLUMNS, 2, 1, 4963, zero),
        (MOTION, 0, 3, 6970, zero),
        (MOTION, 1, 2, 8098, zero),
    ] {
        check_termination(
            stream,
            picture,
            edit,
            &format!(
                "VVC slice {slice}, CABAC subset 0 at slice data RBSP byte 0, local CTU row 0"
            ),
            field,
        );
    }
}

#[test]
fn the_edge_record_limit_preserves_the_native_picture_and_slice_tail() {
    // VTM 24.0, eight vertical slices of flat input. The first pair
    // has a joint tree at 512x1024 and 512x1032. The second pair
    // has global dual trees. From 512x1360 to 512x1368 the extra
    // eight coded rows cross the worst-case edge record limit.
    let joint = include_bytes!("../../vtm-wpp-slices-limit.vvc");
    let partial = include_bytes!("../../vtm-wpp-slices-large.vvc");
    let dual = include_bytes!("../../vtm-wpp-slices-dual-fit.vvc");
    let above = include_bytes!("../../vtm-wpp-slices-dual-large.vvc");
    for bytes in [&joint[..], partial, dual, above] {
        let mut order = VvcOutputOrder::default();
        let mut support = DecodeSupport::default();
        let frame = &assemble(bytes)[0];
        support
            .advance(frame, &order.observe(frame, ()).unwrap())
            .unwrap();
    }
    for (bytes, pixels, trace, edit, row) in [
        (
            &joint[..],
            "edc5a0aa55d5d8c36b8b74d828dca6c6aec39f19287d410c0e9da9548da369da",
            "fcea1650cef4f77433857689bda38e59bfc3b40950ea6e8ed6a1069ed43f0ade",
            163,
            2,
        ),
        (
            partial,
            "0c931f864d27b371e5ec645f8236640483eb1d83c875676e580016a1bc17619d",
            "f60e20407bbae87d049ae51458fc8b7eb504c897c867caf78c35efffe8093a48",
            160,
            0,
        ),
        (
            dual,
            "bc6c4804cc8151ee9aaa4f2661bb5492d4e4ce80ab4d233f688e7b61081d4dbc",
            "d6a5243308a22dc839ce7f30f067100b70520cfb6c52ceb40fd4201da3dbc62e",
            245,
            20,
        ),
    ] {
        let pictures = alongside(bytes, BUDGET);
        assert_eq!(native_sha256(&pictures[0]), pixels);
        assert_eq!(trace_digest(&pictures, true), trace);
        check_termination(
            bytes,
            0,
            edit,
            &format!(
                "VVC slice 0, CABAC subset {row} at slice data RBSP byte {}, local CTU row {row}",
                row * 2
            ),
            "byte_alignment_bit_equal_to_zero",
        );
    }
    // Above the limit the native API exposes only each slice's
    // final position. DPH cannot verify intermediate alignment.
    let pictures = alongside(above, BUDGET);
    assert_eq!(
        native_sha256(&pictures[0]),
        "b62a9181309570a176d381f5d27e6790bde6e6bcb708a5c6b6c661c9145049ad"
    );
    assert_eq!(
        pictures[0].block_map(),
        Err(BlockMapError::Unsupported("tile or slice partitions"))
    );
    let extra = [&above[..655], &[1], &above[655..]].concat();
    check_bad_tail(
        above,
        &extra,
        0,
        "VVC slice 7, CABAC end in slice data RBSP byte 44",
        None,
    );
}
