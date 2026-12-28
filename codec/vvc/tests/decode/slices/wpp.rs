//! VTM 24.0, 10-bit 4:2:0 or monochrome, CTU 64 or 128, one tile per rectangular slice.
//! These use the same low-delay P configuration as COLUMNS. No SAO,
//! ALF or TMVP. Each WPP context handoff stays inside one VCL NAL.
#[path = "wpp/columns.rs"]
mod columns;

use super::super::{assert_motion, native_sha256};
use super::{
    BlockMapError, COLUMNS, DecodeSupport, Decoder, HashCheck, HashMethod, VvcOutputOrder,
    alongside, assemble, check_bad_tail, check_termination, trace_digest, verify,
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
fn the_geometric_limit_can_be_refined_without_losing_the_slice_tail() {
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
        (
            above,
            "b62a9181309570a176d381f5d27e6790bde6e6bcb708a5c6b6c661c9145049ad",
            "8f32bf4ed4e11802df03c3353dddb155dcd96a8a51fd02222b7437cc49e92dec",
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
    let extra = [&above[..655], &[1], &above[655..]].concat();
    check_bad_tail(
        above,
        &extra,
        0,
        "VVC slice 7, CABAC end in slice data RBSP byte 44",
        None,
    );
}

#[test]
fn monochrome_splits_and_reference_history_do_not_require_chroma() {
    // VTM 24.0. A changing ramp with a checkerboard in one corner.
    // 120x240 with four slices and implicit offsets, then 128x192
    // with two slices, explicit offsets and a 32-sample transform limit.
    let implicit = include_bytes!("../../vtm-wpp-slices-gray-p.vvc");
    let tb32 = include_bytes!("../../vtm-wpp-slices-gray-tb32.vvc");
    for (stream, trace, hashes, mv) in [
        (
            &implicit[..],
            "8cc094c6a7486f9b3c9dc8fc36621ca5533cb603ad526bfad8a13681e4e3fafb",
            [
                "9a9b4a4b83409f1c159e1663969ff30eb4ea017eb4698b599d427c727eacc987",
                "08f3d085d3b745ea11c29eb98cbbf85c01ecfb3b69001c9c0079d640bc010faa",
                "17d6d580c699db2691cc5c7213deb61672af3a34e6c930502a935129b6482add",
            ],
            [64, 1920],
        ),
        (
            tb32,
            "7dcad05265caa043a524dfcc1a6e58af9e48c030487f062757360e6a42e8732a",
            [
                "80676f3a027a6c9fcf29912e4fbdf1a1f3deae18b626ecf10b499f69dff2b99e",
                "85fbcff271c29f4fb14c1fab0df5ff0738d55b06ae334c8cf0c7204e5dcbf5bb",
                "2f712dffcec0fea600c8493fad6da5efad0c9507f48ed07e3237a22d359d62f7",
            ],
            [1024, 512],
        ),
    ] {
        let pictures = alongside(stream, BUDGET);
        assert_eq!(pictures.len(), hashes.len());
        assert_eq!(trace_digest(&pictures, true), trace);
        let first = pictures[0].block_map().unwrap().at(8, 0).unwrap();
        assert_eq!((first.rect.width, first.rect.height), (4, 4));
        assert_motion(&pictures[2], (0, 0), 1, 0, mv);
        let mut support = DecodeSupport::default();
        let mut order = VvcOutputOrder::default();
        let mut replay = Decoder::with_block_maps(BUDGET);
        for (i, frame) in assemble(stream).iter().enumerate() {
            support
                .advance(frame, &order.observe(frame, ()).unwrap())
                .unwrap();
            let pic = if i < 2 {
                replay.decode_without_block_map(frame)
            } else {
                replay.decode(frame)
            }
            .unwrap()
            .unwrap();
            assert_eq!(pic.chroma_format(), codec_vvc::VvcChromaFormat::Monochrome);
            assert_eq!((pic.rows(1).len(), pic.rows(2).len()), (0, 0));
            assert_eq!(native_sha256(&pic), hashes[i]);
            assert!(pic.hash_checks().eq([HashCheck::Compared {
                method: HashMethod::Md5,
                y: true,
                chroma: None,
            }]));
            if i == 2 {
                assert_eq!(pic.block_map(), pictures[i].block_map());
            }
        }
    }
    check_termination(
        implicit,
        1,
        517,
        "VVC slice 3, CABAC subset 0 at slice data RBSP byte 0, local CTU row 0",
        "byte_alignment_bit_equal_to_zero",
    );
    check_termination(
        tb32,
        1,
        442,
        "VVC slice 1, CABAC subset 1 at slice data RBSP byte 9, local CTU row 1",
        "byte_alignment_bit_equal_to_zero",
    );
}

#[test]
fn monochrome_alignment_is_checked_even_without_a_picture_hash() {
    // Eight one-column slices, 512x1032 with a partial last CTU.
    let stream = include_bytes!("../../vtm-wpp-slices-gray-large.vvc");
    let pictures = alongside(stream, BUDGET);
    assert_eq!(
        native_sha256(&pictures[0]),
        "4bc086b49d98be1c6782aef23e6df0d90bcf499f297351f716f24dc8e986eedd"
    );
    assert_eq!(
        trace_digest(&pictures, true),
        "f60e20407bbae87d049ae51458fc8b7eb504c897c867caf78c35efffe8093a48"
    );
    // Omit suffix DPH. The native reader would miss this bad bit
    // even with a matching luma hash.
    check_termination(
        &stream[..506],
        0,
        151,
        "VVC slice 0, CABAC subset 0 at slice data RBSP byte 0, local CTU row 0",
        "byte_alignment_bit_equal_to_zero",
    );
}

#[test]
fn sparse_intra_subsets_check_modes_and_implicit_termination() {
    // VTM 24.0. At 512x1408 the patterned corner uses 2 MIP, 1 MRL,
    // 9 ISP and 17 coded luma TBs. At 512x1616 the 64x64 luma CUs
    // and the dual chroma tree require MaxTbSizeY=32 tiling.
    let modes = include_bytes!("../../vtm-wpp-slices-sparse-intra.vvc");
    let tiled = include_bytes!("../../vtm-wpp-slices-sparse-tb32.vvc");
    for (stream, pixels, trace) in [
        (
            &modes[..],
            "8ae76c6d2afd99dfe3b0b93a4c31d027288553886192e29770cc9316fc603114",
            "95ee46169d545f3c362bad97c8c86520947d6a644e537d29ff53ea92d31ac867",
        ),
        (
            tiled,
            "98befbb7a2c5fdf20c5dc0c3cf85323766ef4495f526651719a3167e35ab5b51",
            "9fd6dc1a049349ae68b785a2414c81b0a20c059635ca414acb0baca8c0165959",
        ),
    ] {
        let pictures = alongside(stream, BUDGET);
        assert_eq!(native_sha256(&pictures[0]), pixels);
        assert_eq!(trace_digest(&pictures, true), trace);
    }
    check_termination(
        modes,
        0,
        369,
        "VVC slice 0, CABAC subset 1 at slice data RBSP byte 191, local CTU row 1",
        "byte_alignment_bit_equal_to_zero",
    );
    check_termination(
        tiled,
        0,
        201,
        "VVC slice 0, CABAC subset 1 at slice data RBSP byte 3, local CTU row 1",
        "end_of_subset_one_bit",
    );
}

#[test]
fn every_wpp_row_counts_towards_the_intra_bin_bound() {
    // VTM 24.0, flat 10-bit pictures. The 512x2056 monochrome
    // slices have explicit offsets. At 512x3072 and 512x3080 the
    // 4:2:0 slices contain 48 or 49 implicit two-byte subsets each.
    let gray = include_bytes!("../../vtm-wpp-slices-sparse-gray.vvc");
    let at = include_bytes!("../../vtm-wpp-slices-sparse-limit.vvc");
    for (stream, pixels, leaves, edit, row) in [
        (
            &gray[..],
            "c9e68c5fefcaba99f8094765de6689410c7eec79333c03ddf8644cb6762b36c7",
            272,
            216,
            30,
        ),
        (
            at,
            "960c9734f9a7d611b0f91e2c0df7965de9355984a0a9e35607046b843c477ecf",
            384,
            248,
            46,
        ),
    ] {
        let pictures = alongside(stream, BUDGET * 2);
        assert_eq!(native_sha256(&pictures[0]), pixels);
        let map = pictures[0].block_map().unwrap();
        assert_eq!(map.units().len(), leaves);
        assert!(map.retained_bytes() <= BUDGET * 2);
        check_termination(
            stream,
            0,
            edit,
            &format!(
                "VVC slice 0, CABAC subset {row} at slice data RBSP byte {}, local CTU row {row}",
                row * 2
            ),
            "byte_alignment_bit_equal_to_zero",
        );
    }

    // Row 49 exceeds the picture-wide bin bound. Direct column storage
    // still fits, including the final partial CTU row.
    let over = include_bytes!("../../vtm-wpp-slices-sparse-over.vvc");
    let pictures = alongside(over, BUDGET * 2);
    assert_eq!(
        native_sha256(&pictures[0]),
        "b88b58dd4240cea6d1b7ccec98d64978f19082258b9a751e41ce0f3bded8e707"
    );
    let map = pictures[0].block_map().unwrap();
    assert_eq!(map.units().len(), 400);
    let last = map.at(511, 3079).unwrap();
    assert_eq!((last.slice_index, last.ctu_address), (7, 391));
    check_termination(
        over,
        0,
        985,
        "VVC slice 7, CABAC subset 47 at slice data RBSP byte 94, local CTU row 47",
        "byte_alignment_bit_equal_to_zero",
    );
    let extra = [&over[..988], &[1], &over[988..]].concat();
    check_bad_tail(
        over,
        &extra,
        0,
        "VVC slice 7, CABAC end in slice data RBSP byte 97",
        None,
    );
}

#[test]
fn a_skipped_cu_may_have_only_one_coded_bin() {
    // VTM 24.0, flat 512x2048. D_CABAC and D_SYNTAX confirm that
    // after cu_skip_flag, one candidate infers merge_idx without
    // reading it. MMVD signals its flag even when the index is inferred.
    let single = include_bytes!("../../vtm-wpp-slices-skip-one.vvc");
    let two = include_bytes!("../../vtm-wpp-slices-skip-two.vvc");
    let mmvd = include_bytes!("../../vtm-wpp-slices-skip-mmvd.vvc");
    let wide = include_bytes!("../../vtm-wpp-slices-skip-wide.vvc");
    let chain = include_bytes!("../../vtm-wpp-slices-sparse-p.vvc");
    for (stream, candidates, enabled, inter_count) in [
        (&single[..], 1, false, 256),
        (two, 2, false, 256),
        (mmvd, 1, true, 256),
        (wide, 1, false, 64),
        (chain, 6, false, 256),
    ] {
        let frames = assemble(stream);
        let seq = frames[0].config().sequence();
        assert_eq!(6 - seq.sps_six_minus_max_num_merge_cand, candidates);
        assert_eq!(seq.sps_mmvd_enabled_flag, enabled);
        let pictures = alongside(stream, BUDGET * 2);
        assert_eq!(pictures.len(), if candidates == 6 { 3 } else { 2 });
        assert_eq!(pictures[0].block_map().unwrap().units().len(), 256);
        for (i, picture) in pictures.iter().enumerate() {
            assert_eq!(
                native_sha256(picture),
                "14a5bc6b7a99b94d2822f9fa2da13e5e0cb0ec869b45ffd3e808ee0434b57e2f"
            );
            if i == 0 {
                continue;
            }
            // Wide uses CTU 128 and only 64 subsets. The other
            // pictures have 256 subsets at two bytes per subset.
            let bits: u32 = frames[i]
                .slices()
                .iter()
                .map(|s| s.unparsed_rbsp_bits)
                .sum();
            assert_eq!(bits, if inter_count == 64 { 1024 } else { 4096 });
            // With a single candidate the arithmetic proof alone no
            // longer fits. The adjacent-column bound still does.
            let map = picture.block_map().unwrap();
            assert_eq!(map.units().len(), inter_count);
            assert!(map.units().iter().all(|cu| cu.skip && cu.merge));
            assert_motion(picture, (511, 2047), 0, i as i32 - 1, [0, 0]);
        }
    }
    check_termination(
        chain,
        1,
        792,
        "VVC slice 0, CABAC subset 0 at slice data RBSP byte 0, local CTU row 0",
        "byte_alignment_bit_equal_to_zero",
    );
    let extra = [&single[..1488], &[1], &single[1488..]].concat();
    check_bad_tail(
        single,
        &extra,
        1,
        "VVC slice 7, CABAC end in slice data RBSP byte 63",
        None,
    );
}

#[test]
fn minimum_blocks_bound_every_slice_including_partial_ctus() {
    // VTM 24.0, constant 128 input, Log2MinCuSize=3, MMVD=0 and
    // MaxNumMergeCand=1. 512x4096 would fit even at two 8x8 trees.
    // 1920x1080 has a partial final row of CTU 128 and 15 slices.
    let limit = include_bytes!("../../vtm-wpp-slices-min8-limit.vvc");
    let hd = include_bytes!("../../vtm-wpp-slices-min8-hd.vvc");
    for (bytes, last, counts, pixels) in [
        (
            &limit[..],
            (511, 4095),
            [512, 512],
            "5578a10b6a9cced4d402119b139ad16ccb57305650c23cbb471e1435ca80edc9",
        ),
        (
            hd,
            (1919, 1079),
            [660, 210],
            "e6b40de2552563fd951bdfc52e97117f90b09f19c948f1b2a597bda5f153511e",
        ),
    ] {
        let pictures = alongside(bytes, 4 * BUDGET);
        assert_eq!(pictures.len(), counts.len());
        for (picture, count) in pictures.iter().zip(counts) {
            assert_eq!(native_sha256(picture), pixels);
            let map = picture.block_map().unwrap();
            assert_eq!(map.units().len(), count);
            let cu = map.at(last.0, last.1).unwrap();
            assert_eq!(
                cu.ctu_address,
                (last.1 / map.ctu_size + 1) * (last.0 / map.ctu_size + 1) - 1
            );
            assert_eq!(cu.slice_index, (last.0 / map.ctu_size) as usize);
        }
        assert_motion(&pictures[1], last, 0, 0, [0, 0]);
    }
}

#[test]
fn minimum_blocks_and_inferred_splits_keep_the_actual_dual_tree_and_motion() {
    // 504x1416, CTU 64, global dual tree. An animated 48x48
    // pattern in each plane leaves both right and bottom edges flat.
    let bytes = include_bytes!("../../vtm-wpp-slices-min8-dual.vvc");
    let frames = assemble(bytes);
    let seq = frames[0].config().sequence();
    assert_eq!(seq.sps_log2_min_luma_coding_block_size_minus2, 1);
    assert_eq!(seq.sps_qtbtt_dual_tree_intra_flag, Some(true));
    let pictures = alongside(bytes, BUDGET);
    assert_eq!(
        native_sha256(&pictures[0]),
        "ef1302df912c73e4170c4d04c4e2e846c2d595fbf7fe17f8f3d39ad614ee957c"
    );
    assert_eq!(
        native_sha256(&pictures[1]),
        "34ec7b4c7ac78382739513a8936b1bbf3d120c814a1f1e4215e80c66c4e16eef"
    );
    assert_eq!(
        trace_digest(&pictures, true),
        "5b3a3907ac23d2aaddee7ee86ef833cad5870cdf32874b0a0ef2c67bfde58ef6"
    );
    assert_motion(&pictures[1], (0, 24), 0, 0, [20, 16]);
    assert_motion(&pictures[1], (503, 1415), 0, 0, [0, 0]);
    check_termination(
        bytes,
        1,
        2364,
        "VVC slice 2, CABAC subset 17 at slice data RBSP byte 34, local CTU row 17",
        "byte_alignment_bit_equal_to_zero",
    );
}

#[test]
fn a_global_dual_tree_applies_to_the_intra_picture_only() {
    // VTM 24.0, 504x4184, Log2MinCuSize=3, 48x48 moving corners.
    // 63*523 minimum blocks fit one tree but exceed the limit at two.
    let joint = include_bytes!("../../vtm-wpp-slices-min8-joint.vvc");
    let mixed = include_bytes!("../../vtm-wpp-slices-min8-mixed.vvc");
    for (stream, dual, inter_count, intra_pixels, inter_pixels) in [
        (
            &joint[..],
            false,
            760,
            "fcccfdfc3679759c3b01f63df30430e0b8ff5094b36ff76d8d7b928a18f5f3e1",
            "e9c1203fd2eecb29ac77b969ed98417c45387819584ae75b0b3b3755bac72502",
        ),
        (
            mixed,
            true,
            753,
            "a991e24c53a0689e4be900a4c57da0c21383629f96b838d607c9817d1eb01c03",
            "fa72991a907654bd406f543f0af8e3f1483391dd1ea99ab6461b21ce3cd11070",
        ),
    ] {
        let frames = assemble(stream);
        let seq = frames[0].config().sequence();
        assert_eq!(seq.sps_qtbtt_dual_tree_intra_flag, Some(dual));
        assert_eq!(seq.sps_log2_min_luma_coding_block_size_minus2, 1);
        let pictures = alongside(stream, 4 * BUDGET);
        assert_eq!(native_sha256(&pictures[0]), intra_pixels);
        assert_eq!(native_sha256(&pictures[1]), inter_pixels);
        // The global dual-tree picture uses a column window. Neither
        // P picture has a global chroma tree.
        assert_eq!(
            pictures[0].block_map().unwrap().units().len(),
            if dual { 919 } else { 979 }
        );
        let map = pictures[1].block_map().unwrap();
        assert_eq!(map.units().len(), inter_count);
        let last = map.at(503, 4183).unwrap();
        assert_eq!((last.rect.width, last.rect.height), (8, 8));
        assert_eq!((last.slice_index, last.ctu_address), (7, 527));
        assert_motion(&pictures[1], (0, 24), 0, 0, [20, 16]);
        assert_motion(&pictures[1], (503, 4183), 0, 0, [0, 0]);
    }
    check_termination(
        mixed,
        1,
        3532,
        "VVC slice 2, CABAC subset 43 at slice data RBSP byte 86, local CTU row 43",
        "byte_alignment_bit_equal_to_zero",
    );
}

#[test]
fn an_intra_chroma_tree_charges_one_leaf_per_sixteen_chroma_samples() {
    // VTM 24.0, seven column slices, 48x48 patterns on a flat field.
    // 408x2056 and 408x2064 have identical entropy payload lengths.
    // At the larger height the geometric bound exceeds MAX_CUS.
    let fit = include_bytes!("../../vtm-wpp-slices-chroma-fit.vvc");
    let above = include_bytes!("../../vtm-wpp-slices-chroma-above.vvc");
    for bytes in [&fit[..], above] {
        let frames = assemble(bytes);
        let seq = frames[0].config().sequence();
        assert_eq!(seq.sps_log2_min_luma_coding_block_size_minus2, 0);
        assert_eq!(seq.sps_qtbtt_dual_tree_intra_flag, Some(true));
        let bits: u32 = frames[0]
            .slices()
            .iter()
            .map(|s| s.unparsed_rbsp_bits)
            .sum();
        assert_eq!(bits, 11336);
    }
    let pictures = alongside(fit, BUDGET);
    assert_eq!(
        native_sha256(&pictures[0]),
        "29fcbce24aee34dc91d34b03c1acf466a2d633601fb570cdf8dbe3ca91632ae9"
    );
    assert_eq!(
        trace_digest(&pictures, true),
        "83415c2d2cb275b671902c71fd98c4d04d03ef7c92822def8e9a65f0f0088e9d"
    );
    check_termination(
        fit,
        0,
        1362,
        "VVC slice 2, CABAC subset 17 at slice data RBSP byte 34, local CTU row 17",
        "byte_alignment_bit_equal_to_zero",
    );

    let pictures = alongside(above, BUDGET);
    assert_eq!(
        native_sha256(&pictures[0]),
        "ac7c429a261f41e86052db79fdba30356f34955e6302fe679be7e9384c95fa12"
    );
    // At 2064 lines the chroma tree is projected two columns at a time.
    assert_eq!(
        trace_digest(&pictures, true),
        "a2000be0fa2b77b109abe6944950a2b6cc889dca8131514712d1250857f69399"
    );
    check_termination(
        above,
        0,
        1362,
        "VVC slice 2, CABAC subset 17 at slice data RBSP byte 34, local CTU row 17",
        "byte_alignment_bit_equal_to_zero",
    );
    let extra = [&above[..1734], &[1], &above[1734..]].concat();
    check_bad_tail(
        above,
        &extra,
        0,
        "VVC slice 6, CABAC end in slice data RBSP byte 74",
        None,
    );
}
