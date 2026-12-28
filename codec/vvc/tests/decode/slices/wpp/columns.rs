//! VTM 24.0, gradient bands at the top and bottom of a flat field.
//! The height makes the whole-picture CU projection exceed its cap.
//! Check native, uncropped samples including real tile-boundary changes.
use super::{
    BUDGET, BlockMapError, Decoder, HashCheck, HashMethod, alongside, assemble, assert_motion,
    check_bad_tail, check_termination, native_sha256, trace_digest,
};

const FILTERED: &[u8] = include_bytes!("../../../vtm-wpp-slices-rolling-p.vvc");

#[test]
fn adjacent_columns_filter_each_boundary_once_before_reference_use() {
    // 512x2160, 8 columns, one CTU each. VTM's vertical pass changes
    // samples on the column seams of all three pictures, in every plane.
    let closed = include_bytes!("../../../vtm-wpp-slices-rolling-off.vvc");
    for (bytes, across, counts, hashes) in [
        (
            FILTERED,
            true,
            [433, 310, 345],
            [
                "26dfe7b902e1c33cb89985a841d37b22d16a69059a605f69633756a927adb477",
                "dfb08d22cee2b645cc672bf21d73d14d32c26188061924e2f8223d07a280309b",
                "28ec074406ca1eff5f752dc89976375fc5e234cb11164b320110d84f90b93785",
            ],
        ),
        (
            closed,
            false,
            [437, 304, 332],
            [
                "9c0b85955fb41391aaf858d1a50ef63c7de7715d6812f5698d31dfbfa042f3e2",
                "1f7abc95e9f5377dca6d7d729befe563b82eb89b7581495f0ff23911d6322f58",
                "424ed0090c62c7cb0101ad8fc12b6a7078f0cdb4663b6615698ebf71bcce2df2",
            ],
        ),
    ] {
        let frames = assemble(bytes);
        let grid = frames[0].config().picture().grid.as_ref().unwrap();
        assert_eq!(grid.pps_loop_filter_across_tiles_enabled_flag, Some(true));
        assert_eq!(
            grid.pps_loop_filter_across_slices_enabled_flag,
            Some(across)
        );
        let pictures = alongside(bytes, 2 * BUDGET);
        assert_eq!(pictures.len(), 3);
        for (i, pic) in pictures.iter().enumerate() {
            assert_eq!(native_sha256(pic), hashes[i]);
            assert_eq!(
                pic.hash_checks().collect::<Vec<_>>(),
                [HashCheck::Compared {
                    method: HashMethod::Md5,
                    y: true,
                    chroma: Some([true, true]),
                }]
            );
            let map = pic.block_map().unwrap();
            assert_eq!(map.units().len(), counts[i]);
            for cu in map.units() {
                let x = cu.rect.x / 64;
                assert_eq!(cu.slice_index as u32, x);
                assert_eq!(cu.ctu_address, (cu.rect.y / 64) * 8 + x);
            }
        }
        if across {
            assert_motion(&pictures[1], (64, 0), 0, 0, [20, -4]);
            assert_motion(&pictures[2], (0, 0), 1, 0, [32, 0]);
            assert_motion(&pictures[2], (12, 2112), 1, 0, [64, 0]);
            // Reconstruct the two references with an exhausted map budget
            // and with collection switched off, then observe the last P.
            let mut tiny = Decoder::with_block_maps(1);
            let mut replay = Decoder::with_block_maps(2 * BUDGET);
            for (i, frame) in frames.iter().enumerate() {
                let small = tiny.decode(frame).unwrap().unwrap();
                assert_eq!(small.block_map(), Err(BlockMapError::BudgetExceeded));
                assert_eq!(native_sha256(&small), hashes[i]);
                let restored = if i < 2 {
                    replay.decode_without_block_map(frame)
                } else {
                    replay.decode(frame)
                }
                .unwrap()
                .unwrap();
                assert_eq!(native_sha256(&restored), hashes[i]);
                if i == 2 {
                    assert_eq!(restored.block_map(), pictures[i].block_map());
                }
            }
        }
    }
}

#[test]
fn a_late_bad_row_discards_completed_columns_before_restart() {
    check_termination(
        FILTERED,
        1,
        4837,
        "VVC slice 6, CABAC subset 27 at slice data RBSP byte 58, local CTU row 27",
        "byte_alignment_bit_equal_to_zero",
    );
}

#[test]
fn a_full_hd_dual_tree_uses_absolute_addresses_through_the_last_partial_row() {
    // 1920x1080, CTU 128, global dual-tree intra. Each adjacent pair
    // reserves 21,600 original leaves, 21,600 copies and 1,728 grid units.
    let stream = include_bytes!("../../../vtm-wpp-slices-rolling-hd.vvc");
    let pictures = alongside(stream, 4 * BUDGET);
    assert_eq!(
        native_sha256(&pictures[0]),
        "314dd75e1fd54e6abfbe76538da236c80526f421d3022f36ad364512a05e4b5e"
    );
    let map = pictures[0].block_map().unwrap();
    assert_eq!(map.units().len(), 1347);
    let last = map.at(1919, 1079).unwrap();
    assert_eq!((last.slice_index, last.ctu_address), (14, 134));
}

#[test]
fn intra_columns_cross_the_motion_grid_limit_and_check_each_subset() {
    // 384x2184 and 384x2192. Only the first pair would fit with
    // a motion grid. These I slices use neither IBC nor palette.
    let fit = include_bytes!("../../../vtm-wpp-slices-rolling-fit.vvc");
    let above = include_bytes!("../../../vtm-wpp-slices-rolling-above.vvc");
    let pictures = alongside(fit, BUDGET);
    assert_eq!(
        native_sha256(&pictures[0]),
        "a31f034b21978b0cc91ae24d6ac5f500582be7b3b9e510ccb54bbf99dc1ae126"
    );
    assert_eq!(
        trace_digest(&pictures, true),
        "d5bad8c3edae568d660b2c266acbe2a1e8a35d9f1f2d187571a2b62fdf3299d3"
    );
    let pictures = alongside(above, BUDGET);
    assert_eq!(
        native_sha256(&pictures[0]),
        "444f9ebd598c87579e605e4cd7b163598900e70b94a6efe26dc266bc2dedf583"
    );
    assert_eq!(
        trace_digest(&pictures, true),
        "06f4a645c50da59abc26f36f58eab673666f42c0223edf71b8a83e7cd2e4b359"
    );
    // The native dispatcher accepts this flipped alignment bit and
    // still matches all three DPH components. VTM rejects the subset.
    check_termination(
        above,
        0,
        3020,
        "VVC slice 5, CABAC subset 33 at slice data RBSP byte 296, local CTU row 33",
        "byte_alignment_bit_equal_to_zero",
    );
    let extra = [&above[..3115], &[1], &above[3115..]].concat();
    check_bad_tail(
        above,
        &extra,
        0,
        "VVC slice 5, CABAC end in slice data RBSP byte 461",
        None,
    );
}

#[test]
fn intra_columns_keep_real_transform_splits_above_the_inter_limit() {
    // VTM 24.0, 384x2192, CTU 64, MaxTbSizeY 32. The native path
    // loses CABAC synchronization in the valid stream.
    let bytes = include_bytes!("../../../vtm-wpp-slices-rolling-above-tb32.vvc");
    let pictures = alongside(bytes, BUDGET);
    assert_eq!(
        native_sha256(&pictures[0]),
        "f7c75757d9a091eece4b082e1329266dd5e8128ee08b1140c46600a76a70df60"
    );
    assert_eq!(
        trace_digest(&pictures, true),
        "5eabc6b5aa38c158fdf1aee2208434b67202cbd185178b851bb5bab6f84148da"
    );
    check_termination(
        bytes,
        0,
        2080,
        "VVC slice 5, CABAC subset 33 at slice data RBSP byte 283, local CTU row 33",
        "byte_alignment_bit_equal_to_one",
    );
}

#[test]
fn local_chroma_and_joint_cus_share_the_same_projection() {
    // This 384x2280 picture used to fall back to native decoding.
    // VTM reports 274 joint and 43 separate chroma leaves.
    let bytes = include_bytes!("../../../vtm-wpp-slices-rolling-fallback.vvc");
    let pictures = alongside(bytes, BUDGET);
    assert_eq!(
        native_sha256(&pictures[0]),
        "249cbd0f5a586791d756e893234eb367ea7e4071f01f8bb23a655676dc638783"
    );
    assert_eq!(
        trace_digest(&pictures, true),
        "c3efefa5d6ea5a6777779d7498eee32c6b558522d84b386430dc07b9076e9893"
    );
    // Four distinct 4x4 predictions share one 8x8 chroma region.
    let map = pictures[0].block_map().unwrap();
    for (x, y, mode) in [(8, 2272, 0), (12, 2272, 0), (8, 2276, 63), (12, 2276, 64)] {
        let cu = map.at(x, y).unwrap();
        assert_eq!(
            (cu.rect.x, cu.rect.y, cu.rect.width, cu.rect.height),
            (x, y, 4, 4)
        );
        assert_eq!((cu.qp_y, cu.intra_mode), (29, Some(mode)));
    }
    check_termination(
        bytes,
        0,
        3005,
        "VVC slice 5, CABAC subset 34 at slice data RBSP byte 298, local CTU row 34",
        "byte_alignment_bit_equal_to_zero",
    );
    let extra = [&bytes[..3173], &[1], &bytes[3173..]].concat();
    check_bad_tail(
        bytes,
        &extra,
        0,
        "VVC slice 5, CABAC end in slice data RBSP byte 466",
        None,
    );
}

#[test]
fn global_chroma_and_luma_trees_keep_independent_geometry_at_the_limit() {
    // 640x1568, CTU 128. VTM reports 369 luma and 291 chroma leaves.
    let bytes = include_bytes!("../../../vtm-wpp-slices-rolling-chroma-dual.vvc");
    let pictures = alongside(bytes, 2 * BUDGET);
    assert_eq!(
        native_sha256(&pictures[0]),
        "7b2fc6debaeecda6ee1ed0b6aa8dfa633ab978b4cb398c39065f6b1bfc826e61"
    );
    let map = pictures[0].block_map().unwrap();
    assert_eq!(map.units().len(), 369);
    let small = map.at(212, 1548).unwrap();
    assert_eq!(
        (small.rect.width, small.rect.height, small.intra_mode),
        (4, 4, Some(50))
    );
    let last = map.at(639, 1567).unwrap();
    assert_eq!((last.slice_index, last.ctu_address), (4, 64));
    assert_eq!(
        (last.rect.width, last.rect.height, last.intra_mode),
        (32, 16, Some(53))
    );
    check_termination(
        bytes,
        0,
        5048,
        "VVC slice 4, CABAC subset 11 at slice data RBSP byte 626, local CTU row 11",
        "byte_alignment_bit_equal_to_zero",
    );
}

#[test]
fn the_intra_window_limit_still_preserves_native_samples_and_final_tail_checks() {
    // At 384x2648 the widest pair needs 65,671 slots. Only the
    // native final CABAC position remains available.
    let bytes = include_bytes!("../../../vtm-wpp-slices-rolling-chroma-limit.vvc");
    let pictures = alongside(bytes, 2 * BUDGET);
    assert_eq!(
        native_sha256(&pictures[0]),
        "4c43d1825413f1d876b56ae113581029bb9a81970aa284d2bd13a92b2944aae4"
    );
    assert_eq!(
        pictures[0].block_map(),
        Err(BlockMapError::Unsupported("tile or slice partitions"))
    );
    let extra = [&bytes[..3260], &[1], &bytes[3260..]].concat();
    check_bad_tail(
        bytes,
        &extra,
        0,
        "VVC slice 5, CABAC end in slice data RBSP byte 459",
        None,
    );
}

#[test]
fn intra_transform_windows_keep_cu_geometry_and_the_quantizers_of_each_tree() {
    // VTM 24.0, 504x1680, 32-sample steps in each 64x64 CU, dQP
    // and two local Cb/Cr/joint offset entries. The interior transform
    // edges change samples in both passes. Slice seams are filtered.
    let joint = include_bytes!("../../../vtm-wpp-slices-rolling-tb32-joint.vvc");
    let dual = include_bytes!("../../../vtm-wpp-slices-rolling-tb32-dual.vvc");
    for (bytes, separate, pixels, trace) in [
        (
            &joint[..],
            false,
            "5c86c3b90ed40f8628bcb7199bc21d3092f35c621daad63dd27a51865d77049e",
            "4964344f823288524fb8698b4e83379552d5e9a2ae31bb67b84e58c3d8114017",
        ),
        (
            dual,
            true,
            "e956a9a318c4db9c8f9b9f69da83ed548a0aa5acda71aa2b1e54c0514a0dd72c",
            "4828e12d7bae9a1504783fa659267b046a21df9c3bb2d3c2332f8239c1ba56c3",
        ),
    ] {
        let frames = assemble(bytes);
        let frame = &frames[0];
        let sps = frame.config().sequence();
        let pps = frame.config().picture();
        assert_eq!(sps.sps_max_luma_transform_size_64_flag, Some(false));
        assert_eq!(sps.sps_qtbtt_dual_tree_intra_flag, Some(separate));
        assert!(pps.pps_cu_qp_delta_enabled_flag);
        assert_eq!(pps.pps_cb_qp_offset_list, [2, -3]);
        assert_eq!(pps.pps_cr_qp_offset_list, [-1, 3]);
        assert_eq!(pps.pps_joint_cbcr_qp_offset_list, [1, 2]);
        assert!(
            frame
                .slices()
                .iter()
                .all(|s| s.controls.sh_cu_chroma_qp_offset_enabled_flag == Some(true))
        );
        let pictures = alongside(bytes, BUDGET);
        assert_eq!(native_sha256(&pictures[0]), pixels);
        assert_eq!(trace_digest(&pictures, true), trace);
        let map = pictures[0].block_map().unwrap();
        let first = map.at(0, 0).unwrap();
        assert_eq!((first.rect.width, first.rect.height), (64, 64));
        assert!(std::ptr::eq(first, map.at(63, 63).unwrap()));
        let next = map.at(0, 64).unwrap();
        assert_eq!((next.slice_qp_y, next.qp_y), (29, 28));
        let last = map.at(503, 1679).unwrap();
        assert_eq!(
            (last.slice_index, last.ctu_address, last.qp_y),
            (7, 215, 30)
        );
    }
    check_termination(
        joint,
        0,
        1714,
        "VVC slice 5, CABAC subset 18 at slice data RBSP byte 171, local CTU row 18",
        "byte_alignment_bit_equal_to_zero",
    );
    check_termination(
        dual,
        0,
        2012,
        "VVC slice 6, CABAC subset 23 at slice data RBSP byte 226, local CTU row 23",
        "end_of_subset_one_bit",
    );
}

#[test]
fn isp_only_filters_new_transform_edges_and_preserves_the_previous_border() {
    // VTM 24.0, CTU 64, MaxTbSizeY=32, EncDbOpt=0, high deblocking
    // offsets. The 22 horizontal and 23 vertical ISP CUs include a
    // 4x32 CU split into four 1x32 luma transform blocks.
    let bytes = include_bytes!("../../../vtm-wpp-slices-rolling-isp-joint.vvc");
    let frames = assemble(bytes);
    let sps = frames[0].config().sequence();
    let pps = frames[0].config().picture();
    assert!(sps.sps_isp_enabled_flag);
    assert_eq!(sps.sps_qtbtt_dual_tree_intra_flag, Some(false));
    assert_eq!(pps.pps_luma_beta_offset_div2, Some(12));
    assert_eq!(pps.pps_luma_tc_offset_div2, Some(6));
    let pictures = alongside(bytes, 2 * BUDGET);
    let pic = &pictures[0];
    assert_eq!(
        native_sha256(pic),
        "c332c107761dde002560b43cb03699eeb06c28e072eb6176930228dc48ef4cd8"
    );
    let map = pic.block_map().unwrap();
    assert_eq!(map.units().len(), 487);
    let narrow = map.at(255, 63).unwrap();
    assert_eq!((narrow.rect.width, narrow.rect.height), (4, 32));
    assert!(std::ptr::eq(narrow, map.at(252, 32).unwrap()));
    // The next vertical seam at x=384 uses the final 2-sample P-side
    // transform of this 8x8 CU. Reusing the CU width changes the sample
    // at (382, 2147) after the subsequent horizontal pass.
    let border = map.at(383, 2148).unwrap();
    assert_eq!(
        (border.rect.width, border.rect.height, border.slice_index),
        (8, 8, 5)
    );
    assert_eq!(pic.rows(0).nth(2147).unwrap()[382], 393);
    let tiny = Decoder::with_block_maps(1)
        .decode(&frames[0])
        .unwrap()
        .unwrap();
    assert_eq!(tiny.block_map(), Err(BlockMapError::BudgetExceeded));
    assert_eq!(native_sha256(&tiny), native_sha256(pic));
    check_termination(
        bytes,
        0,
        5390,
        "VVC slice 7, CABAC subset 32 at slice data RBSP byte 489, local CTU row 32",
        "byte_alignment_bit_equal_to_zero",
    );
}

#[test]
fn dual_tree_isp_preserves_chroma_edges_and_the_original_cu_quantizers() {
    // VTM 24.0, 504x1680. Seven horizontal and twelve vertical
    // ISP CUs use the luma tree. The last column is partial.
    let bytes = include_bytes!("../../../vtm-wpp-slices-rolling-isp-dual.vvc");
    let frames = assemble(bytes);
    let sps = frames[0].config().sequence();
    assert_eq!(sps.sps_qtbtt_dual_tree_intra_flag, Some(true));
    assert!(sps.sps_isp_enabled_flag);
    let pictures = alongside(bytes, BUDGET);
    assert_eq!(
        native_sha256(&pictures[0]),
        "f6fe1fe5efd9a58d71a5e76c68e06cfecf089276319dbbf40b4c8500835f4e3d"
    );
    assert_eq!(
        trace_digest(&pictures, true),
        "6db3448f43a80c4577fe0a9747334df5f334962c104d107aa4f90dad28f6e81d"
    );
    check_termination(
        bytes,
        0,
        11583,
        "VVC slice 7, CABAC subset 24 at slice data RBSP byte 906, local CTU row 24",
        "byte_alignment_bit_equal_to_one",
    );
}

#[test]
fn allowing_isp_without_using_it_still_walks_oversized_intra_cus() {
    // VTM 24.0 reports ISPMode=0 throughout this joint-tree picture.
    let bytes = include_bytes!("../../../vtm-wpp-slices-rolling-isp-unused.vvc");
    assert!(assemble(bytes)[0].config().sequence().sps_isp_enabled_flag);
    let pictures = alongside(bytes, BUDGET);
    assert_eq!(
        native_sha256(&pictures[0]),
        "94f33ab488069ce6f4b5bde9fe8deca5a6fb36e90a58a3208ee2af8193a97fb5"
    );
    assert_eq!(
        trace_digest(&pictures, true),
        "cbf02fc7ef7ece8a373564edff0b84edcc0793695ee3bc6563065e52106b3616"
    );
}
