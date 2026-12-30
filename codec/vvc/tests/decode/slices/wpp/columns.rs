//! VTM 24.0, gradient bands at the top and bottom of a flat field.
//! The height makes the whole-picture CU projection exceed its cap.
//! Check native, uncropped samples including real tile-boundary changes.
use super::{
    BUDGET, BlockMapError, DecodeSupport, Decoder, HashCheck, HashMethod, VvcOutputOrder,
    alongside, assemble, assert_motion, check_bad_tail, check_termination, native_sha256,
    trace_digest,
};

#[path = "columns/lmcs.rs"]
mod lmcs;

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
    // reserves 17,280 luma, 4,320 chroma and 1,728 grid units.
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
fn global_chroma_and_luma_trees_keep_independent_geometry() {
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
fn direct_component_storage_checks_the_previously_unobserved_rows() {
    // At 384x2648 duplicating all original CUs exceeded the window limit.
    let bytes = include_bytes!("../../../vtm-wpp-slices-rolling-chroma-limit.vvc");
    let pictures = alongside(bytes, 2 * BUDGET);
    assert_eq!(
        native_sha256(&pictures[0]),
        "4c43d1825413f1d876b56ae113581029bb9a81970aa284d2bd13a92b2944aae4"
    );
    let map = pictures[0].block_map().unwrap();
    assert_eq!(map.units().len(), 536);
    let last = map.at(383, 2647).unwrap();
    assert_eq!(
        (last.slice_index, last.ctu_address, last.intra_mode),
        (5, 251, Some(61))
    );
    check_termination(
        bytes,
        0,
        3136,
        "VVC slice 5, CABAC subset 40 at slice data RBSP byte 310, local CTU row 40",
        "byte_alignment_bit_equal_to_zero",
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
fn independent_ctu_trees_use_only_the_live_component_records() {
    // VTM 24.0, 1024x2160, CTU 128. The vertical pass changes 124
    // luma and 1,148 samples in each chroma plane along column seams.
    let bytes = include_bytes!("../../../vtm-wpp-slices-rolling-2160.vvc");
    let pictures = alongside(bytes, 4 * BUDGET);
    assert_eq!(
        native_sha256(&pictures[0]),
        "f4244efd8f909e0dff23aef44a625bde1ad6929f04cc3aab8866f8380a0fbd61"
    );
    let map = pictures[0].block_map().unwrap();
    assert_eq!(map.units().len(), 769);
    let last = map.at(1023, 2159).unwrap();
    assert_eq!(
        (last.slice_index, last.ctu_address, last.intra_mode),
        (7, 135, Some(63))
    );
    check_termination(
        bytes,
        0,
        8539,
        "VVC slice 7, CABAC subset 15 at slice data RBSP byte 823, local CTU row 15",
        "end_of_subset_one_bit",
    );
}

#[test]
fn full_width_intra_columns_check_wpp_before_returning_uhd_pixels() {
    // Level 6.3, CTU 128, MaxTbSizeY 64. Two 2160-line columns
    // still fit the component budget. There are 30 such walkers.
    let bytes = include_bytes!("../../../vtm-wpp-slices-rolling-uhd.vvc");
    let pictures = alongside(bytes, 16 * BUDGET);
    let pic = &pictures[0];
    assert_eq!(
        native_sha256(pic),
        "17c3631f41270d9dd292b296305875abcd156f88f797ea79b9e9f94e673b89a3"
    );
    assert_eq!(
        pic.hash_checks().collect::<Vec<_>>(),
        [HashCheck::Compared {
            method: HashMethod::Md5,
            y: true,
            chroma: Some([true, true])
        }]
    );
    let map = pic.block_map().unwrap();
    assert_eq!(map.units().len(), 2855);
    assert!(map.retained_bytes() <= 16 * BUDGET);
    for cu in map.units() {
        let x = cu.rect.x / 128;
        assert_eq!(cu.slice_index as u32, x);
        assert_eq!(cu.ctu_address, (cu.rect.y / 128) * 30 + x);
    }
    let last = map.at(3839, 2159).unwrap();
    assert_eq!(
        (
            last.rect.width,
            last.rect.height,
            last.qp_y,
            last.intra_mode
        ),
        (32, 16, 29, Some(63))
    );
    let small = Decoder::with_block_maps(8 * BUDGET)
        .decode(&assemble(bytes)[0])
        .unwrap()
        .unwrap();
    assert_eq!(small.block_map(), Err(BlockMapError::BudgetExceeded));
    for c in 0..3 {
        assert!(pic.rows(c).eq(small.rows(c)));
    }
    check_termination(
        bytes,
        0,
        33068,
        "VVC slice 29, CABAC subset 15 at slice data RBSP byte 820, local CTU row 15",
        "end_of_subset_one_bit",
    );
}

#[test]
fn uhd_isp_columns_share_preflight_and_keep_directional_filter_order() {
    // CTU 128, MaxTbSizeY 32, 260 ISP CUs. Each 2160-line column
    // pair costs at most 46,656 slots including preserved splits.
    let bytes = include_bytes!("../../../vtm-wpp-slices-rolling-isp-uhd.vvc");
    let frame = &assemble(bytes)[0];
    let sps = frame.config().sequence();
    assert!(sps.sps_isp_enabled_flag);
    assert_eq!(sps.sps_max_luma_transform_size_64_flag, Some(false));
    let batch = VvcOutputOrder::default().observe(frame, ()).unwrap();
    DecodeSupport::default().advance(frame, &batch).unwrap();
    let pictures = alongside(bytes, 16 * BUDGET);
    let pic = &pictures[0];
    assert_eq!(
        native_sha256(pic),
        "1c1aa3ad86124cd90d6f1842b73d4078d9c6bbe13ab8dc113454a861fb370058"
    );
    // Repeating vertical internal edges or dropping horizontal ones
    // changes these samples independently.
    assert_eq!(pic.rows(0).nth(2143).unwrap()[2104], 399);
    assert_eq!(pic.rows(0).nth(38).unwrap()[3496], 474);
    let map = pic.block_map().unwrap();
    assert_eq!(map.units().len(), 2904);
    let last = map.at(3839, 2159).unwrap();
    assert_eq!(
        (
            last.slice_index,
            last.ctu_address,
            last.rect.width,
            last.rect.height
        ),
        (29, 509, 8, 16)
    );
    check_termination(
        bytes,
        0,
        35884,
        "VVC slice 29, CABAC subset 15 at slice data RBSP byte 855, local CTU row 15",
        "byte_alignment_bit_equal_to_zero",
    );
}

#[test]
fn wide_intra_columns_with_implicit_transforms_pass_preflight_and_reconstruction() {
    // CTU 64, MaxTbSizeY 32. This requires the same subset walker
    // even without a block-map request.
    let bytes = include_bytes!("../../../vtm-wpp-slices-rolling-hd-tb32.vvc");
    let frame = &assemble(bytes)[0];
    let batch = VvcOutputOrder::default().observe(frame, ()).unwrap();
    DecodeSupport::default().advance(frame, &batch).unwrap();
    let pictures = alongside(bytes, 4 * BUDGET);
    assert_eq!(
        native_sha256(&pictures[0]),
        "11618876c693f91527a52371f2894d99c9908cf9d1025c7373b3c0a574b582b5"
    );
    let map = pictures[0].block_map().unwrap();
    assert_eq!(map.units().len(), 1419);
    let last = map.at(1919, 1079).unwrap();
    assert_eq!(
        (last.slice_index, last.ctu_address, last.intra_mode),
        (29, 509, Some(61))
    );
}

#[test]
fn joint_tree_transform_groups_fit_the_full_window_budget() {
    // 320x5120, CTU 64, MaxTbSizeY 32. A single 64x64 observation
    // supplies four filter records per component. The upper bound
    // is 40,960 luma + 20,480 chroma + 4,096 grid slots.
    let bytes = include_bytes!("../../../vtm-wpp-slices-rolling-exact.vvc");
    let pictures = alongside(bytes, 2 * BUDGET);
    assert_eq!(
        native_sha256(&pictures[0]),
        "e1b75e18266697c234a7a1acd94d015f85888418dc5172d10ffbaf0b8272d282"
    );
    let map = pictures[0].block_map().unwrap();
    assert_eq!(map.units().len(), 442);
    let last = map.at(319, 5119).unwrap();
    assert_eq!(
        (last.rect.width, last.rect.height, last.ctu_address),
        (64, 64, 399)
    );
    assert!(std::ptr::eq(last, map.at(256, 5056).unwrap()));
    check_termination(
        bytes,
        0,
        3350,
        "VVC slice 4, CABAC subset 78 at slice data RBSP byte 561, local CTU row 78",
        "byte_alignment_bit_equal_to_zero",
    );
}

#[test]
fn native_columns_capture_ibc_and_pictures_over_the_local_grid_limit() {
    // At 640x3040, CTU 128, two columns and their grids need 65,664
    // slots. The second sequence fits but uses a real IBC prediction
    // at (0, 32), with motion-dependent boundary strength.
    let over = include_bytes!("../../../vtm-wpp-slices-rolling-overflow.vvc");
    let ibc = include_bytes!("../../../vtm-wpp-slices-rolling-ibc.vvc");
    for (bytes, hash, enabled) in [
        (
            over.as_slice(),
            "847fa1429e996a8c0f20fd4859f21605b0222f81dc2724d0c321225e9f8044a7",
            false,
        ),
        (
            ibc.as_slice(),
            "5d7bc00432a14b36309b9a6201817dc0365e90425bcc447f48952f66ff23963b",
            true,
        ),
    ] {
        assert_eq!(
            assemble(bytes)[0].config().sequence().sps_ibc_enabled_flag,
            enabled
        );
        let pictures = alongside(bytes, 4 * BUDGET);
        assert_eq!(native_sha256(&pictures[0]), hash);
        let map = pictures[0].block_map().unwrap();
        crate::blocks::check_index(map);
        assert_eq!(map.units().len(), if enabled { 1058 } else { 578 });
        assert!(
            map.units()
                .iter()
                .all(|cu| cu.slice_index == (cu.rect.x / map.ctu_size) as usize)
        );
        if enabled {
            assert_eq!(map.at(0, 32).unwrap().mode, codec_vvc::decode::Mode::Ibc);
        }
    }
    // Capture does not move the native dispatcher's final CABAC position.
    let extra = [&over[..5507], &[1], &over[5507..]].concat();
    check_bad_tail(
        over,
        &extra,
        0,
        "VVC slice 4, CABAC end in slice data RBSP byte 958",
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

#[test]
fn retained_isp_block_supplies_the_next_vertical_seam() {
    // 384x2648 with 65 ISP CUs. At x=320, losing the previous
    // column's vertical split changes five luma samples.
    let bytes = include_bytes!("../../../vtm-wpp-slices-rolling-isp-joint-tall.vvc");
    let pictures = alongside(bytes, 2 * BUDGET);
    let pic = &pictures[0];
    assert_eq!(
        native_sha256(pic),
        "858d250ad5adfea233d936a00266341ff76831b04b8a61eb2f756d611992ed3d"
    );
    let map = pic.block_map().unwrap();
    assert_eq!(map.units().len(), 523);
    let p = map.at(319, 2628).unwrap();
    assert_eq!(
        (p.rect.x, p.rect.width, p.rect.height, p.slice_index, p.qp_y),
        (312, 8, 4, 4, 28)
    );
    assert!(std::ptr::eq(p, map.at(312, 2631).unwrap()));
    assert_eq!(pic.rows(0).nth(2628).unwrap()[318], 398);
    check_termination(
        bytes,
        0,
        4685,
        "VVC slice 5, CABAC subset 40 at slice data RBSP byte 546, local CTU row 40",
        "byte_alignment_bit_equal_to_zero",
    );
}

#[test]
fn dual_tree_isp_uses_the_actual_luma_splits_at_2160_lines() {
    // MaxTbSizeY 32, CTU 128. VTM reports 73 ISP blocks, including
    // a 4x8 luma block and horizontal splits along the last CTU row.
    let bytes = include_bytes!("../../../vtm-wpp-slices-rolling-isp-dual-2160.vvc");
    let pictures = alongside(bytes, 4 * BUDGET);
    let pic = &pictures[0];
    assert_eq!(
        native_sha256(pic),
        "c0b92bcf7ff615a8b020be4ff61f7ea1b904e7d53de33268ab1a3c40be77c4f6"
    );
    let map = pic.block_map().unwrap();
    assert_eq!(map.units().len(), 778);
    let split = map.at(20, 2144).unwrap();
    assert_eq!(
        (split.rect.width, split.rect.height, split.ctu_address),
        (4, 8, 128)
    );
    assert_eq!(pic.rows(0).nth(2139).unwrap()[8], 502);
    assert_eq!(pic.rows(0).nth(2144).unwrap()[759], 462);
    // Three emulation-prevention bytes precede this row.
    check_termination(
        bytes,
        0,
        9500,
        "VVC slice 7, CABAC subset 15 at slice data RBSP byte 846, local CTU row 15",
        "byte_alignment_bit_equal_to_zero",
    );
}

#[test]
fn isp_storage_is_bounded_even_when_no_split_is_used() {
    let unused = include_bytes!("../../../vtm-wpp-slices-rolling-isp-unused-tall.vvc");
    assert!(assemble(unused)[0].config().sequence().sps_isp_enabled_flag);
    let pictures = alongside(unused, 2 * BUDGET);
    assert_eq!(
        native_sha256(&pictures[0]),
        "8986c7cf31cf41df6310fcd959450da6d7f30783807ca6668211472b343458ea"
    );
    let map = pictures[0].block_map().unwrap();
    assert_eq!(map.units().len(), 282);
    let first = map.at(0, 0).unwrap();
    assert_eq!((first.rect.width, first.rect.height), (64, 64));

    // Both CTU-64 pictures now fit. An ISP backup no longer needs a
    // separate allocation while an unsplit luma cell is still free.
    let fit = include_bytes!("../../../vtm-wpp-slices-rolling-isp-limit.vvc");
    let taller = include_bytes!("../../../vtm-wpp-slices-rolling-isp-overflow.vvc");
    let pictures = alongside(fit, 2 * BUDGET);
    assert_eq!(
        native_sha256(&pictures[0]),
        "b1f157ac32a0bf7299e0fd1393703fceb3070f6f0c3d1c44f4a86003f71bbf17"
    );
    let map = pictures[0].block_map().unwrap();
    assert_eq!(map.units().len(), 632);
    assert_eq!(map.at(383, 3895).unwrap().ctu_address, 365);
    let pictures = alongside(taller, 2 * BUDGET);
    assert_eq!(
        native_sha256(&pictures[0]),
        "632a02184e9b467117974b145019e750c2467186282aebacd5c38ec5ba788600"
    );
    let map = pictures[0].block_map().unwrap();
    assert_eq!(map.units().len(), 445);
    assert_eq!(map.at(383, 3903).unwrap().ctu_address, 365);
}

#[test]
fn large_joint_intra_cus_keep_their_real_transform_boundaries_across_columns() {
    // VTM 24.0 640x1536, CTU 128, five one-tile WPP slices. The
    // first CU has coded residuals in all four 64x64 luma transforms.
    // With MaxTbSizeY 32 the same CU uses sixteen transforms.
    let tb64 = include_bytes!("../../../vtm-wpp-slices-rolling-joint128-p.vvc");
    let tb32 = include_bytes!("../../../vtm-wpp-slices-rolling-joint128-tb32.vvc");
    for (bytes, max64, count, full, hash) in [
        (
            &tb64[..],
            true,
            201,
            13,
            "a202e5e8a841afb7f3e30184997a7cb7a13a60c4483af336d96748f0cf538e6d",
        ),
        (
            &tb32[..],
            false,
            321,
            8,
            "51bf648be321a001cf06a09d38cd4b598db06b97cad0311eb5182c92b2405364",
        ),
    ] {
        let frames = assemble(bytes);
        assert_eq!(
            frames[0]
                .config()
                .sequence()
                .sps_max_luma_transform_size_64_flag,
            Some(max64)
        );
        let pictures = alongside(bytes, 2 * BUDGET);
        assert_eq!(native_sha256(&pictures[0]), hash);
        let map = pictures[0].block_map().unwrap();
        assert_eq!(map.units().len(), count);
        assert_eq!(
            map.units()
                .iter()
                .filter(|u| (u.rect.width, u.rect.height) == (128, 128))
                .count(),
            full
        );
        assert!(std::ptr::eq(
            map.at(0, 0).unwrap(),
            map.at(127, 127).unwrap()
        ));
        if max64 {
            assert_eq!(
                native_sha256(&pictures[1]),
                "cb75410d9bd3adcaa65eb6fd1c4cbabbb5b3b80ba1a64fdaead664c4dfc49dc3"
            );
        }
    }
    check_termination(
        tb64,
        0,
        928,
        "VVC slice 3, CABAC subset 7 at slice data RBSP byte 133, local CTU row 7",
        "byte_alignment_bit_equal_to_zero",
    );
}

#[test]
fn one_subset_per_column_keeps_the_crossing_filter_order() {
    // Same 640x1536 VTM steps as the WPP stream. With synchronization
    // off, all twelve CTU rows share one CABAC engine in each slice.
    for (bytes, across, hash) in [
        (
            include_bytes!("../../../vtm-slices-joint128.vvc"),
            true,
            "a202e5e8a841afb7f3e30184997a7cb7a13a60c4483af336d96748f0cf538e6d",
        ),
        (
            include_bytes!("../../../vtm-slices-joint128-off.vvc"),
            false,
            "8c8df1a10acf1e3cbb93e83dda3f91e530cfde92807c5df841f4e03819689135",
        ),
    ] {
        let frame = &assemble(bytes)[0];
        let grid = frame.config().picture().grid.as_ref().unwrap();
        assert_eq!(grid.pps_loop_filter_across_tiles_enabled_flag, Some(across));
        assert_eq!(
            grid.pps_loop_filter_across_slices_enabled_flag,
            Some(across)
        );
        assert_eq!(frame.slices().len(), 5);
        let pictures = alongside(bytes, 2 * BUDGET);
        assert_eq!(native_sha256(&pictures[0]), hash);
        let map = pictures[0].block_map().unwrap();
        assert_eq!(map.units().len(), 201);
        assert_eq!(map.at(639, 1535).unwrap().ctu_address, 59);
    }

    // 384x384 with textured borders. VTM's SAO changes 31336 Y,
    // 6929 Cb and 6870 Cr samples after deblocking.
    let bytes = include_bytes!("../../../vtm-slices-joint128-sao.vvc");
    let pictures = alongside(bytes, BUDGET);
    assert_eq!(
        native_sha256(&pictures[0]),
        "5c14780d42701d3777031e99f55d607fdf6a7e40dfc3141c25c846183f77b3d6"
    );
    assert_eq!(
        trace_digest(&pictures, true),
        "5fdc65a4c032138f8d7730871fa1d5501aad95cde22f27f912846dffe2224f57"
    );
}

#[test]
fn column_slices_preserve_joint_intra_cus_in_inter_pictures() {
    // VTM 24.0, 512x384. In POC 2 of each MaxTbSizeY 64 stream
    // the two bottom CTUs of slice 2 are 128x128 intra CUs.
    let p = include_bytes!("../../../vtm-slices-joint128-p.vvc");
    for (bytes, wpp, trace, hash) in [
        (
            &p[..],
            false,
            "6681647e59b6b505fe469468f04f644935d7ee4319bd6cf94a647841562d3f2d",
            "fa7008cc1dcb23bc3aefd7e3f7dd973f3475fed14535ee167987630237d2722b",
        ),
        (
            include_bytes!("../../../vtm-slices-joint128-b.vvc"),
            false,
            "0ee22db22b8ff057ef5009cc77d7f8c9495d795030fd7e81a9f1f5fea9b304b0",
            "32b5282d65a5fb38f63010b28df1762241751264bbd6b2133ddaaabc2aa67eb7",
        ),
        (
            include_bytes!("../../../vtm-wpp-slices-joint128-sao-b.vvc"),
            true,
            "0f3f3d3aa5fb65cd4b8d6a7af7530481a62384ae6988b2d20d5de212cf5ad351",
            "91bcf550fe86f87974e6847f5dce0e5a38606fab45202018c9f7346548b1c0db",
        ),
        (
            include_bytes!("../../../vtm-slices-joint128-tb32-p.vvc"),
            false,
            "9e0abe93020e3de2e36b72030901af99856fa0ed3ac76abee75dc8e363c937e2",
            "6c1d2ec284a9ec72a47c953a7de67e64d66c9d692a6aaca60a35e7ae8ac3323c",
        ),
    ] {
        let frames = assemble(bytes);
        let mut order = VvcOutputOrder::default();
        let mut support = DecodeSupport::default();
        for frame in &frames {
            let batch = order.observe(frame, ()).unwrap();
            support.advance(frame, &batch).unwrap();
            assert_eq!(frame.slices().len(), 4);
            for slice in frame.slices() {
                assert_eq!(
                    slice.controls.sh_entry_point_offset_minus1.len(),
                    if wpp { 2 } else { 0 }
                );
            }
        }
        let pictures = alongside(bytes, BUDGET);
        assert_eq!(trace_digest(&pictures, true), trace);
        assert_eq!(native_sha256(pictures.last().unwrap()), hash);
        for pic in &pictures {
            assert!(pic.hash_checks().eq([HashCheck::Compared {
                method: HashMethod::Md5,
                y: true,
                chroma: Some([true, true]),
            }]));
        }
    }

    // A byte after the last CTU of the unobserved I picture must
    // not enter the DPB or become the first P picture's prefix.
    let extra = [&p[..394], &[1], &p[394..]].concat();
    check_bad_tail(
        p,
        &extra,
        0,
        "VVC slice 3, CABAC end in slice data RBSP byte 59",
        None,
    );
}

const CCALF_P: &[u8] = include_bytes!("../../../vtm-slices-joint128-ccalf-p.vvc");
const CCALF_I_HASH: &str = "21eff921241ee250d1e553745411d4bb844b796484dd8782976d6f22af6c46bf";

#[test]
fn every_column_uses_the_active_alf_sets_after_sao_before_reference_use() {
    // VTM 24.0, 384x384, three 128-wide slices. The coded APS IDs
    // move from 7 to 6 after a referenced P picture. The CC filters
    // read pre-ALF luma, including SAO changes, at both boundaries.
    let pictures = alongside(CCALF_P, BUDGET);
    assert_eq!(
        trace_digest(&pictures, true),
        "e2be494edb42d713929a8bbcd8179b41c79fda885fab0c06fa4fef440fcba0c6"
    );
    let mut replay = Decoder::with_block_maps(BUDGET);
    let frames = assemble(CCALF_P);
    assert_eq!(frames.len(), 3);
    for ((frame, pic), (aps, hash)) in frames.iter().zip(&pictures).zip([
        (7, CCALF_I_HASH),
        (
            7,
            "52b354e7b23fc371e2c89efee19f3cff12a37370fd853ca45954270e86196499",
        ),
        (
            6,
            "4b83a947da8c419e2afd478d9764b349d86a5c01890acfde321a56717b40ff30",
        ),
    ]) {
        assert_eq!(frame.slices().len(), 3);
        for sh in frame.slices() {
            assert_eq!(sh.sh_alf_aps_id_luma, [aps]);
            assert_eq!(sh.sh_alf_aps_id_chroma, Some(aps));
            assert_eq!(sh.sh_alf_cc_cb_aps_id, Some(aps));
            assert_eq!(sh.sh_alf_cc_cr_aps_id, Some(aps));
        }
        assert_eq!(native_sha256(pic), hash);
        let bare = replay.decode_without_block_map(frame).unwrap().unwrap();
        assert_eq!(native_sha256(&bare), hash);
        assert_eq!(bare.block_map(), Err(BlockMapError::Disabled));
    }
}

#[test]
fn ph_filters_clip_at_either_a_slice_or_a_tile_boundary() {
    // VTM 24.0 signalled disabled CC filters in the PH while coding
    // their CTU syntax. Enable both with APS 7 and realign the PH.
    // DecoderApp then matches the encoder reconstruction byte for byte.
    let open = include_bytes!("../../../vtm-wpp-slices-joint128-ccalf-ph.vvc");
    let closed = include_bytes!("../../../vtm-wpp-slices-joint128-ccalf-ph-off.vvc");
    // The two independent VTM encodings differ only in these PPS flags.
    let mut tiles = *closed;
    tiles[126] ^= 0x20;
    tiles[127] ^= 0x04;
    let closed_hash = "defaa4388ba7f00f893e351f73c0a167833c9a12333ca92e074dc9c0d0255dc7";
    for (bytes, tile, slice, hash) in [
        (&open[..], true, true, CCALF_I_HASH),
        (closed, true, false, closed_hash),
        (&tiles, false, true, closed_hash),
    ] {
        let frame = &assemble(bytes)[0];
        let pps = frame.config().picture();
        let grid = pps.grid.as_ref().unwrap();
        assert_eq!(grid.pps_loop_filter_across_tiles_enabled_flag, Some(tile));
        assert_eq!(grid.pps_loop_filter_across_slices_enabled_flag, Some(slice));
        assert_eq!(pps.pps_alf_info_in_ph_flag, Some(true));
        assert_eq!(pps.pps_sao_info_in_ph_flag, Some(true));
        let ph = frame.picture_header();
        assert_eq!(ph.ph_alf_aps_id_luma, [7]);
        assert_eq!(ph.ph_alf_aps_id_chroma, Some(7));
        assert_eq!(ph.ph_alf_cc_cb_aps_id, Some(7));
        assert_eq!(ph.ph_alf_cc_cr_aps_id, Some(7));
        assert!(
            frame
                .slices()
                .iter()
                .all(|sh| sh.sh_alf_enabled_flag.is_none())
        );
        let pictures = alongside(bytes, BUDGET);
        assert_eq!(native_sha256(&pictures[0]), hash);
        assert_eq!(
            trace_digest(&pictures, true),
            "5fdc65a4c032138f8d7730871fa1d5501aad95cde22f27f912846dffe2224f57"
        );
    }
    // Restore the original PH. DecoderApp rejects the first row.
    assert_eq!(&open[250..255], &[0x88, 0x04, 0xff, 0xff, 0x9c]);
    let broken = [&open[..253], &[0x87], &open[255..]].concat();
    check_bad_tail(
        open,
        &broken,
        0,
        "VVC slice 0, CABAC subset 0 at slice data RBSP byte 0, local CTU row 0",
        Some("end_of_subset_one_bit"),
    );
}

#[test]
fn column_filters_allow_independent_component_aliases() {
    // Repeat APS 7 under ID 6. Redirect just one luma, chroma or
    // cross-component reference in the middle slice. VTM decodes all
    // four streams identically. Each selection belongs to its own SH.
    let mut aps = CCALF_P[137..245].to_vec();
    assert_eq!(aps[6], 7);
    aps[6] = 6;
    for (byte, mask) in [(1722, 0x20), (1722, 1), (1723, 0x10), (1723, 1)] {
        let mut bytes = CCALF_P[..4691].to_vec();
        bytes[byte] ^= mask;
        bytes.splice(245..245, aps.iter().copied());
        let pictures = alongside(&bytes, BUDGET);
        assert_eq!(pictures.len(), 1);
        assert_eq!(native_sha256(&pictures[0]), CCALF_I_HASH);
    }
}

// Synthetic VTM 24.0 streams. The ID variants copy ALF APS 7 to
// slot 6 with inverted coefficient signs. Regenerated each DPH from
// DecoderApp's raw output and checked it with a second decode.
const COLUMN_APS: &[u8] = include_bytes!("../../../vtm-slices-joint128-aps.vvc");
const COLUMN_WPP_APS: &[u8] = include_bytes!("../../../vtm-slices-joint128-wpp-aps.vvc");

#[test]
fn column_filters_use_each_aps_before_replacement_and_reference_use() {
    // Derived from CCALF_P. Only the middle I slice switches all four
    // IDs. The two P pictures replace slot 7 and then slot 6.
    for (au, ids) in assemble(COLUMN_APS).iter().zip([[7, 6, 7], [7; 3], [6; 3]]) {
        assert_eq!(au.slices().len(), ids.len());
        for (sh, id) in au.slices().iter().zip(ids) {
            assert_eq!(sh.sh_alf_aps_id_luma, [id]);
            assert_eq!(sh.sh_alf_aps_id_chroma, Some(id));
            assert_eq!(sh.sh_alf_cc_cb_aps_id, Some(id));
            assert_eq!(sh.sh_alf_cc_cr_aps_id, Some(id));
        }
    }
    super::super::check_picture_filters(
        COLUMN_APS,
        3,
        "19e1a6f2fb3863d59232ba06ee66872b132d447d07f6537763bac4e2372922b6",
        |ctu| ctu % 3,
    );
}

#[test]
fn column_filters_keep_ordered_lists_through_wpp_restarts() {
    // vtm-wpp-slices-joint128-lmcs-filters, four 128x384 columns.
    // Insert one bypass bit after each alf_use_aps_flag. All four
    // columns select list entries 0,1,0 in consecutive WPP subsets.
    let au = &assemble(COLUMN_WPP_APS)[0];
    assert_eq!(au.slices().len(), 4);
    for (i, sh) in au.slices().iter().enumerate() {
        assert_eq!(
            sh.sh_alf_aps_id_luma,
            if i % 2 == 0 { [7, 6] } else { [6, 7] }
        );
        assert_eq!(sh.controls.sh_entry_point_offset_minus1.len(), 2);
    }
    super::super::check_picture_filters(
        COLUMN_WPP_APS,
        1,
        "cadd1e7eaea664068ada54aec7a906db29df5e41f34510e12fdb4427b06e9322",
        |ctu| ctu % 4,
    );
}

#[test]
fn column_filters_run_even_with_both_outer_slices_disabled() {
    // lowdelay_P + lossless_mixed, CTU128, 384x128 8-bit 4:2:0,
    // QP 28, no DBF or SAO. Swap the first two independent VCLs
    // and their addresses so only the middle slice uses ALF.
    let stream = include_bytes!("../../../vtm-slices-joint128-gated.vvc");
    let au = &assemble(stream)[0];
    assert_eq!(au.slices().len(), 3);
    for (i, sh) in au.slices().iter().enumerate() {
        assert_eq!(sh.sh_alf_enabled_flag, Some(i == 1));
    }
    super::super::check_picture_filters(
        stream,
        1,
        "959cb2c0d744c768435ea11761066c5f3aba6392c2f25e40d9db51dfd3e8a7a9",
        |ctu| ctu,
    );
}

#[test]
fn column_filters_keep_sao_merges_inside_each_slice() {
    // VTM 24.0, lowdelay_P + lossless_mixed, 384x256 YUV420p8,
    // CTU128, QP 28, WPP, SliceLosslessArray=2, DBF off. Both seams
    // are open for filtering. In the two lossy columns the first CTB
    // signals its own SAO types and the next row merges up in every AU.
    let stream = include_bytes!("../../../vtm-wpp-slices-joint128-local-sao.vvc");
    for au in assemble(stream) {
        assert_eq!(au.slices().len(), 3);
        for (i, sh) in au.slices().iter().enumerate() {
            assert_eq!(sh.controls.sh_entry_point_offset_minus1.len(), 1);
            assert_eq!(sh.controls.sh_sao_luma_used_flag, Some(i != 2));
            assert_eq!(sh.controls.sh_sao_chroma_used_flag, Some(i != 2));
            assert_eq!(sh.sh_alf_enabled_flag, Some(i != 2));
        }
    }
    super::super::check_picture_filters(
        stream,
        3,
        "6b5b6b4e8a46518f9c2e82dac90044d9c9b78ae4193ad0adff4aa8c45f84edd3",
        |ctu| ctu % 3,
    );
    // A bad final alignment bit in the lossless P slice must discard
    // both completed columns and leave the next P without its reference.
    check_termination(
        stream,
        1,
        5641,
        "VVC slice 2, CABAC end in slice data RBSP byte 4",
        "rbsp_alignment_zero_bit",
    );
}

#[test]
fn column_filters_discard_unfinished_aps_grids_and_restart_at_idr() {
    check_termination(
        COLUMN_APS,
        0,
        4740,
        "VVC slice 2, CABAC end in slice data RBSP byte 1475",
        "rbsp_stop_one_bit",
    );
    check_termination(
        COLUMN_WPP_APS,
        0,
        520,
        "VVC slice 3, CABAC end in slice data RBSP byte 65",
        "rbsp_alignment_zero_bit",
    );
}

#[test]
fn split_and_unsplit_luma_share_the_same_column_storage() {
    // VTM 24.0, 384x2160 and 280x2560. The first picture has
    // 21 horizontal and 17 vertical ISP CUs. Its final three blocks
    // are 4x8. The second fills the 65,536-slot window budget
    // on its first two columns, then ends in a 24-pixel-wide tile.
    let uhd = include_bytes!("../../../vtm-wpp-slices-joint128-isp-2160.vvc");
    let limit = include_bytes!("../../../vtm-wpp-slices-joint128-isp-limit.vvc");
    for (stream, hash, trace, count) in [
        (
            &uhd[..],
            "dea6341638a611778145bfb4dee6ba9208ac78ebeea448461be272f567982683",
            "521844f125a5d5c2cb50c726ffe2e4767552efc4113c2343c74cd5b7016e7c99",
            379,
        ),
        (
            &limit[..],
            "4a8f8415b8c8460528cfc91f2ba26fea03e4d870e199b2bd755db5be561c4523",
            "025ee0ba2448d788a9dfb49a0fa950471d225e5e7728d2dfc03d8011a1a4922c",
            449,
        ),
    ] {
        let frame = &assemble(stream)[0];
        let batch = VvcOutputOrder::default().observe(frame, ()).unwrap();
        DecodeSupport::default().advance(frame, &batch).unwrap();
        let pictures = alongside(stream, BUDGET);
        assert_eq!(native_sha256(&pictures[0]), hash);
        assert_eq!(trace_digest(&pictures, true), trace);
        let map = pictures[0].block_map().unwrap();
        assert_eq!(map.units().len(), count);
        let cu = map.at(128, 128).unwrap();
        assert_eq!(
            (cu.rect.width, cu.rect.height, cu.slice_index),
            (128, 128, 1)
        );

        let mut tiny = Decoder::with_block_maps(1);
        let pic = tiny.decode(frame).unwrap().unwrap();
        assert_eq!(pic.block_map(), Err(BlockMapError::BudgetExceeded));
        assert_eq!(native_sha256(&pic), hash);
    }
    check_termination(
        uhd,
        0,
        4465,
        "VVC slice 2, CABAC subset 15 at slice data RBSP byte 1123, local CTU row 15",
        "byte_alignment_bit_equal_to_zero",
    );
}

const SPARSE: &[u8] = include_bytes!("../../../vtm-wpp-slices-joint128-sparse.vvc");
const SPARSE_HASH: &str = "0bf36f580e9db55487df7ffbfd0c1bda68df7ffaec0fcac19c4206c21cf012c1";

#[test]
fn sparse_joint_columns_over_the_worst_case_limit_use_their_actual_records() {
    // VTM 24.0, 280x2568. The native fallback lost reconstructed
    // neighbours inside 128x128 CUs in the middle column. Remove the
    // suffix DPH as well: the same traversal must prove the result.
    assert_eq!(&SPARSE[3915..3920], &[0, 0, 1, 0, 0xc1]);
    for stream in [SPARSE, &SPARSE[..3915]] {
        let frame = &assemble(stream)[0];
        let batch = VvcOutputOrder::default().observe(frame, ()).unwrap();
        DecodeSupport::default().advance(frame, &batch).unwrap();
        let pictures = alongside(stream, BUDGET);
        let pic = &pictures[0];
        assert_eq!(native_sha256(pic), SPARSE_HASH);
        assert_eq!(
            pic.hash_checks().count(),
            usize::from(stream.len() == SPARSE.len())
        );
        assert_eq!(
            trace_digest(&pictures, true),
            "7f2b93f6a1291893e6ae32b16bf59ece70941f4259bcd5c7d22991cfeb1a220d"
        );
        let map = pic.block_map().unwrap();
        assert_eq!(map.units().len(), 499);
        assert_eq!(map.at(279, 2567).unwrap().ctu_address, 62);
        let large = map.at(128, 128).unwrap();
        assert_eq!((large.rect.width, large.rect.height), (128, 128));
    }
    check_termination(
        SPARSE,
        0,
        3888,
        "VVC slice 2, CABAC subset 19 at slice data RBSP byte 398, local CTU row 19",
        "byte_alignment_bit_equal_to_one",
    );
}

#[test]
fn a_dense_window_stops_before_allocating_an_extra_record_and_can_restart() {
    // VTM 24.0, 264x3136, QP 22, MinQTISlice 4. The first pair of
    // columns exceeds the 60,518 remaining slots after grid charges.
    let dense = include_bytes!("../../../vtm-wpp-slices-joint128-dense.vvc");
    let frame = &assemble(dense)[0];
    let restart = &assemble(&SPARSE[..3915])[0];
    for (mut decoder, collect) in [
        (Decoder::default(), true),
        (Decoder::with_block_maps(1), true),
        (Decoder::with_block_maps(4 * BUDGET), true),
        (Decoder::with_block_maps(BUDGET), false),
    ] {
        let failed = if collect {
            decoder.decode(frame)
        } else {
            decoder.decode_without_block_map(frame)
        };
        assert!(matches!(failed, Err(codec_vvc::decode::DecodeError::Limit)));
        let pic = decoder.decode(restart).unwrap().unwrap();
        assert_eq!(native_sha256(&pic), SPARSE_HASH);
    }
}

fn verify_joint_b(
    stream: &[u8],
    wpp: bool,
    trace: &str,
    hashes: [&str; 3],
) -> Vec<codec_vvc::decode::Picture> {
    let mut order = VvcOutputOrder::default();
    let mut support = DecodeSupport::default();
    for frame in &assemble(stream) {
        let batch = order.observe(frame, ()).unwrap();
        support.advance(frame, &batch).unwrap();
        assert_eq!(frame.slices().len(), 4);
        for slice in frame.slices() {
            assert_eq!(
                slice.controls.sh_entry_point_offset_minus1.len(),
                if wpp { 11 } else { 0 }
            );
        }
    }
    let pictures = alongside(stream, BUDGET);
    assert_eq!(pictures.len(), 5);
    assert_eq!(trace_digest(&pictures, true), trace);
    for pic in &pictures {
        assert!(pic.hash_checks().eq([HashCheck::Compared {
            method: HashMethod::Md5,
            y: true,
            chroma: Some([true, true]),
        }]));
    }
    for (pic, hash) in pictures.iter().skip(2).zip(hashes) {
        assert_eq!(native_sha256(pic), hash);
    }
    pictures
}

#[test]
fn sparse_b_slices_retain_the_joint_intra_transform_grid_across_references() {
    use codec_vvc::decode::{InterMotion, Mode};
    // VTM 24.0 low-delay B, 512x1536, four 1x12-CTU slices. A
    // full-resolution CU bound exceeds the projection cap. B2 has
    // eleven joint 128x128 intra CUs in column 2, each with four TBs.
    // B3 predicts from B2, then B4 from B3. Both entropy layouts
    // give the same 429 leaves (216 bi-predicted) and samples.
    let plain = include_bytes!("../../../vtm-slices-joint128-sparse-b.vvc");
    let wpp = include_bytes!("../../../vtm-wpp-slices-joint128-sparse-b.vvc");
    for (stream, wavefront) in [(&plain[..], false), (&wpp[..], true)] {
        let pictures = verify_joint_b(
            stream,
            wavefront,
            "c56370d52ff780a6b9924b1b3c888f69a4af724b347d791d3a0b3a83a025b070",
            [
                "9c9695438a17b066e2c376aae122ec8c30fd558db2bd14d74810322031703db1",
                "83d18d4aabf75d1d7c00137a2ef294b90cc67e37ec75ba165e3dca3556ced5b6",
                "ca18d2de0f0991c71b628316171aa5bad5c0c5851887fc4bae629c990956e144",
            ],
        );
        let cu = pictures[2].block_map().unwrap().at(256, 128).unwrap();
        assert_eq!(
            (cu.mode, cu.rect.width, cu.rect.height, cu.slice_index),
            (Mode::Intra, 128, 128, 2)
        );
        for (i, x, y) in [(3, 256, 128), (4, 448, 1024)] {
            let unit = pictures[i].block_map().unwrap().at(x, y).unwrap();
            let InterMotion::Translational([Some(l0), Some(l1)]) = unit.motion else {
                panic!("expected bi-prediction");
            };
            for t in [l0, l1] {
                assert_eq!(
                    (t.ref_idx, t.reference.poc(), t.dx_16, t.dy_16),
                    (0, Some(pictures[i - 1].poc()), 0, 0)
                );
            }
        }
    }
    check_termination(
        plain,
        2,
        1248,
        "VVC slice 2, CABAC end in slice data RBSP byte 109",
        "rbsp_alignment_zero_bit",
    );
    check_termination(
        wpp,
        2,
        1511,
        "VVC slice 2, CABAC subset 10 at slice data RBSP byte 109, local CTU row 10",
        "byte_alignment_bit_equal_to_zero",
    );
}

#[test]
fn mmvd_retains_joint_intra_predictions_with_one_regular_merge_candidate() {
    let stream = include_bytes!("../../../vtm-slices-joint128-mmvd-b.vvc");
    let frames = assemble(stream);
    let sequence = frames[2].config().sequence();
    assert_eq!(sequence.sps_six_minus_max_num_merge_cand, 5);
    assert!(sequence.sps_mmvd_enabled_flag);
    verify_joint_b(
        stream,
        false,
        "5bd536096091c661561cced063963c4198a88208c4ac2d5c60fb84188740a1e4",
        [
            "3651979d071f0807423824d9046cc72b3d9d0a52b08ad71889da293201946ab5",
            "c8e899ab7606ca1d45be075e736de4d2dcf41b6d7f954674f5e779afa7d0b0aa",
            "b28f2c3d11584f354d5156f63d55bdd6afed1f0e976db8a2b2a99483a6bb47b9",
        ],
    );
}

#[test]
fn one_bin_skips_and_joint_intra_blocks_share_the_b_picture_projection() {
    let stream = include_bytes!("../../../vtm-slices-joint128-one-merge-b.vvc");
    let frames = assemble(stream);
    let sequence = frames[2].config().sequence();
    assert_eq!(sequence.sps_six_minus_max_num_merge_cand, 5);
    assert!(!sequence.sps_mmvd_enabled_flag);
    // With MMVD off, one candidate allows one-bin skips. B2's
    // 1,216 bits give a conservative bound of 75,776 bins. The
    // projector instead charges its 92 actual luma CUs and any
    // separate chroma leaves.
    assert_eq!(
        frames[2]
            .slices()
            .iter()
            .map(|s| s.unparsed_rbsp_bits)
            .sum::<u32>(),
        1_216
    );
    verify_joint_b(
        stream,
        false,
        "a9a9c9dba4f254bbadb8cfb58fda60e6fc33f8feafa7b4fb5826962769aaccdc",
        [
            "8c46d970625c534e7aa344c02abd1139c3ce80eec74d45cfd3818e1dbe6a2374",
            "324a186dba5fe11b5c8168bb1a3498a36d944f3d18024fc525ff44095ad2af7a",
            "411a231978acbc29c7b32564392c687c9f70f3da84643899b12dedf379da6aa8",
        ],
    );
}

#[test]
fn textured_b_slices_charge_actual_leaves_even_without_a_picture_hash() {
    // Same four VTM columns as the sparse case, with moving textured
    // bands. B2 has just 147 luma CUs despite its 6,192 bits without
    // WPP. VTM reports 1,080 leaves, 264 bi-predicted, and 220 with
    // fractional motion. Native reconstruction used to differ in
    // 175,315 luma samples of B2 and propagate the errors to B3/B4.
    let plain = include_bytes!("../../../vtm-slices-joint128-textured-b.vvc");
    let wpp = include_bytes!("../../../vtm-wpp-slices-joint128-textured-b.vvc");
    let hashes = [
        "d047e73b205441121721152cfd0e81039bf1346fcdc5ae8203a0e56c737cf161",
        "6aeb2306518a823ee76b71e2d0a4185eba0a9f025a738bddda2d469717dd4b4e",
        "fdbee493a8b300af62661ef0aa6c67ed3946a46c54315f8f73b903d15a5d3c82",
    ];
    for (stream, wavefront) in [(&plain[..], false), (&wpp[..], true)] {
        let pictures = verify_joint_b(
            stream,
            wavefront,
            "3927cff402a793ef38e87ed86f184ef0bad90fac8b893444951c1233cc071287",
            hashes,
        );
        assert_eq!(pictures[2].block_map().unwrap().units().len(), 147);
    }
    let mut tiny = Decoder::with_block_maps(1);
    for (i, au) in crate::blocks::without_suffix_sei_from(plain, 0)
        .iter()
        .enumerate()
    {
        let pic = tiny.decode(au).unwrap().unwrap();
        assert_eq!(pic.block_map(), Err(BlockMapError::BudgetExceeded));
        assert_eq!(pic.hash_checks().count(), 0);
        if i >= 2 {
            assert_eq!(native_sha256(&pic), hashes[i - 2]);
        }
    }
    check_termination(
        wpp,
        2,
        7638,
        "VVC slice 2, CABAC subset 10 at slice data RBSP byte 214, local CTU row 10",
        "byte_alignment_bit_equal_to_zero",
    );
}

const DENSE_BUDGET: usize = 8 * 1024 * 1024;

fn check_joint_limit(stream: &[u8], preflight: bool) {
    use codec_vvc::decode::DecodeError;
    let frames = assemble(stream);
    let mut support = DecodeSupport::default();
    let mut order = VvcOutputOrder::default();
    for (i, frame) in frames[..2].iter().enumerate() {
        let batch = order.observe(frame, ()).unwrap();
        let check = support.advance(frame, &batch);
        if i == 1 && preflight {
            assert!(matches!(check, Err(DecodeError::Limit)));
        } else {
            check.unwrap();
        }
    }
    let stripped = crate::blocks::without_suffix_sei_from(stream, 0);
    let reset = &assemble(&SPARSE[..3915])[0];
    for (mut decoder, collect, input) in [
        (Decoder::default(), true, &stripped),
        (Decoder::with_block_maps(1), true, &frames),
        (Decoder::with_block_maps(DENSE_BUDGET), true, &frames),
        (Decoder::with_block_maps(DENSE_BUDGET), false, &stripped),
    ] {
        decoder
            .decode_without_block_map(&input[0])
            .unwrap()
            .unwrap();
        let failure = if collect {
            decoder.decode(&input[1])
        } else {
            decoder.decode_without_block_map(&input[1])
        };
        assert!(matches!(failure, Err(DecodeError::Limit)));
        assert!(matches!(
            decoder.decode(input.get(2).unwrap_or(&input[1])),
            Err(DecodeError::MissingReference)
        ));
        let recovered = decoder.decode(reset).unwrap().unwrap();
        assert_eq!(native_sha256(&recovered), SPARSE_HASH);
    }
}

#[test]
fn joint_projection_counts_chroma_leaves_independently_of_the_block_map() {
    // VTM 24.0, MinQTNonISlice 4, no MTT, B1 QP 20. A flat I
    // picture is followed by a 4x4 checkerboard. At 264x3176 B1
    // contains 52,404 luma plus 13,101 local chroma leaves. At
    // 264x3184 the same partition requires 65,670 records. Both
    // boundaries touch intra blocks and need picture-wide filtering.
    let fit = include_bytes!("../../../vtm-wpp-slices-joint128-dense-fit-b.vvc");
    let over = include_bytes!("../../../vtm-wpp-slices-joint128-dense-limit-b.vvc");
    let pictures = alongside(fit, DENSE_BUDGET);
    let pic = &pictures[1];
    let map = pic.block_map().unwrap();
    assert_eq!(map.units().len(), 52_404);
    assert!(map.retained_bytes() <= DENSE_BUDGET);
    assert_eq!(
        native_sha256(pic),
        "d49b56b23d76e783f1e93735b0f57a914a551e1187667903bfe125a747c3bd93"
    );
    check_joint_limit(over, false);
}

#[test]
fn joint_b_slices_cannot_bypass_the_work_limit_by_returning_to_native_reconstruction() {
    // 15 columns, 1920x1232 (35,481,600 samples) vs 1920x1240
    // (35,712,000). The short B1 is followed by a B2 with joint
    // intra transforms. Native fallback lost 539,628 luma samples in
    // B2 at both sizes. Check the known work bound before reading B1.
    let fit = include_bytes!("../../../vtm-slices-joint128-work-fit-b.vvc");
    let over = include_bytes!("../../../vtm-slices-joint128-work-limit-b.vvc");
    let pictures = alongside(fit, 4 * BUDGET);
    let pic = &pictures[2];
    assert_eq!(pic.block_map().unwrap().units().len(), 385);
    assert_eq!(
        native_sha256(pic),
        "ad80422a05b264613bad0335d76b66a7be292a636e093b0aea7c0d7ff5d1dbe3"
    );
    check_joint_limit(over, true);
}

#[test]
fn sparse_joint_intra_columns_can_outgrow_the_picture_pass_budget() {
    // 16 VTM columns at 2048x1096. Both the single-subset and WPP
    // encodings fit the CABAC bound, but 16 full passes exceed the
    // work limit. The direct two-column path needs no motion grid.
    let plain = include_bytes!("../../../vtm-slices-joint128-work-i.vvc");
    let wpp = include_bytes!("../../../vtm-wpp-slices-joint128-work-i.vvc");
    for (stream, entries) in [(&plain[..], 0), (&wpp[..], 8)] {
        let frame = &assemble(stream)[0];
        let batch = VvcOutputOrder::default().observe(frame, ()).unwrap();
        DecodeSupport::default().advance(frame, &batch).unwrap();
        assert_eq!(frame.slices().len(), 16);
        for slice in frame.slices() {
            assert_eq!(slice.controls.sh_entry_point_offset_minus1.len(), entries);
        }
        let pictures = alongside(stream, 4 * BUDGET);
        let pic = &pictures[0];
        assert_eq!(
            native_sha256(pic),
            "e47d243ef732063640b13b0381375bc4a5cb7c8875fbe230d9bc9cfb9f35ec50"
        );
        // The first crossing in VTM's closed-slice control is four
        // 504s then four 512s. Both edges here are actually filtered.
        let row = pic.rows(0).next().unwrap();
        assert_eq!(&row[124..132], &[506, 507, 507, 508, 508, 509, 509, 510]);
        assert_eq!(&row[380..388], &[517, 516, 515, 514, 512, 511, 510, 509]);
        let map = pic.block_map().unwrap();
        assert_eq!(map.units().len(), 224);
        for i in 0..16 {
            let cu = map.at(128 * i, 0).unwrap();
            assert_eq!(
                (cu.slice_index as u32, cu.rect.width, cu.rect.height),
                (i, 128, 128)
            );
            let last = map.at(128 * i + 127, 1095).unwrap();
            assert_eq!(
                (last.ctu_address, last.rect.width, last.rect.height),
                (128 + i, 32, 8)
            );
        }
    }
    check_termination(
        wpp,
        0,
        714,
        "VVC slice 15, CABAC subset 7 at slice data RBSP byte 20, local CTU row 7",
        "byte_alignment_bit_equal_to_zero",
    );
}

#[test]
fn sparse_joint_intra_still_obeys_both_work_limits() {
    use codec_vvc::decode::DecodeError;

    // 2048x1088x16 exactly equals the picture-pass allowance.
    // At 2168 lines even the direct intra window is out of range.
    let fit = include_bytes!("../../../vtm-wpp-slices-joint128-work-fit-i.vvc");
    let tall = include_bytes!("../../../vtm-slices-joint128-height-limit-i.vvc");
    let pictures = alongside(fit, 4 * BUDGET);
    assert_eq!(pictures[0].block_map().unwrap().units().len(), 160);
    assert_eq!(
        native_sha256(&pictures[0]),
        "5bfacd4ff50426e7b815cf0f635acd4cf1f2a74713c9da96906f5aab8a6cea30"
    );
    let frame = &assemble(tall)[0];
    let batch = VvcOutputOrder::default().observe(frame, ()).unwrap();
    assert!(matches!(
        DecodeSupport::default().advance(frame, &batch),
        Err(DecodeError::Limit)
    ));
    for mut decoder in [Decoder::default(), Decoder::with_block_maps(4 * BUDGET)] {
        assert!(matches!(decoder.decode(frame), Err(DecodeError::Limit)));
    }
}

#[test]
fn isolated_columns_filter_their_interiors_but_never_the_shared_edges() {
    // VTM 24.0 1928x1160, sixteen columns, a partial last CTU on
    // both axes. The closed vertical pass changes 220,818/32,013/46,488
    // Y/Cb/Cr samples. None are at the 15 joins. With both flags set
    // 34,768/17,386/17,400 samples at those joins change.
    let slices = include_bytes!("../../../vtm-wpp-slices-joint128-closed.vvc");
    let tiles = include_bytes!("../../../vtm-slices-joint128-tiles-closed.vvc");
    let open = include_bytes!("../../../vtm-wpp-slices-joint128-open.vvc");
    for (stream, across_tiles, across_slices) in [
        (&slices[..], true, false),
        (&tiles[..], false, true),
        (&open[..], true, true),
    ] {
        let frame = &assemble(stream)[0];
        let grid = frame.config().picture().grid.as_ref().unwrap();
        assert_eq!(
            grid.pps_loop_filter_across_tiles_enabled_flag,
            Some(across_tiles)
        );
        assert_eq!(
            grid.pps_loop_filter_across_slices_enabled_flag,
            Some(across_slices)
        );
        let batch = VvcOutputOrder::default().observe(frame, ()).unwrap();
        DecodeSupport::default().advance(frame, &batch).unwrap();
        let pictures = alongside(stream, 4 * BUDGET);
        let pic = &pictures[0];
        let crossing = across_tiles && across_slices;
        let expected = if crossing {
            "be09339453ab7aa10135af5d8665b30f880b69b7c7cb9d7210beb1f84c92dcb8"
        } else {
            "e99950e8bfea2a9ad2c2e53fa41ebac9fffddfee8af6f1a5b785cebffdb4811f"
        };
        assert_eq!(native_sha256(pic), expected);
        let map = pic.block_map().unwrap();
        assert_eq!(map.units().len(), 547);
        let corner = map.at(1927, 1159).unwrap();
        assert_eq!(
            (
                corner.slice_index,
                corner.ctu_address,
                corner.rect.width,
                corner.rect.height
            ),
            (15, 159, 8, 8)
        );
        let row = pic.rows(0).next().unwrap();
        // The unfiltered control starts this interior TB edge at
        // 480,480,500,500. Opening only the seams leaves it unchanged.
        assert_eq!(&row[62..66], &[488, 489, 491, 492]);
        if crossing {
            assert_eq!(&row[126..130], &[508, 509, 511, 512]);
            assert_eq!(&row[1918..1922], &[508, 508, 508, 508]);
        } else {
            assert_eq!(&row[126..130], &[500, 500, 520, 520]);
            assert_eq!(&row[1918..1922], &[508, 508, 507, 507]);
        }
    }
    check_termination(
        slices,
        0,
        2839,
        "VVC slice 15, CABAC subset 8 at slice data RBSP byte 55, local CTU row 8",
        "byte_alignment_bit_equal_to_zero",
    );
}

#[test]
fn closed_window_retains_isp_edges_even_in_the_eight_sample_tail() {
    // 174 horizontal and 130 vertical ISP CUs. The final 8x8 CU also
    // has a horizontal split, so the last pair needs both passes.
    let stream = include_bytes!("../../../vtm-wpp-slices-joint128-closed-isp.vvc");
    let pictures = alongside(stream, 4 * BUDGET);
    let pic = &pictures[0];
    assert_eq!(
        native_sha256(pic),
        "52ba4baf3a85aaa278f940675e3e29278a5dd4436676081ca80eb6ca235bb9de"
    );
    let map = pic.block_map().unwrap();
    assert_eq!(map.units().len(), 2112);
    let cu = map.at(1927, 1159).unwrap();
    assert_eq!(
        (cu.rect.width, cu.rect.height, cu.intra_mode),
        (8, 8, Some(1))
    );
}

#[test]
fn unfiltered_columns_use_effective_slice_flags_even_with_virtual_boundaries() {
    // VTM 24.0, 16 full-height columns. The same unfiltered samples
    // result from PPS inheritance, an SH override in every slice or
    // enabling ALF in the SPS but leaving it off in every SH.
    let pps = include_bytes!("../../../vtm-wpp-slices-joint128-closed-unfiltered.vvc");
    let overrides = include_bytes!("../../../vtm-slices-joint128-disable-sh.vvc");
    let idle = include_bytes!("../../../vtm-wpp-slices-joint128-idle-alf.vvc");
    let f = &assemble(overrides)[0];
    assert_eq!(
        f.config().picture().pps_deblocking_filter_disabled_flag,
        Some(false)
    );
    assert!(
        f.slices()
            .iter()
            .all(|s| s.controls.sh_deblocking_filter_disabled_flag == Some(true))
    );
    let f = &assemble(idle)[0];
    assert!(f.config().sequence().sps_alf_enabled_flag);
    assert!(
        f.slices()
            .iter()
            .all(|s| s.sh_alf_enabled_flag == Some(false))
    );
    // SPS vertical x=64, or standalone PH horizontal y=80 without
    // the suffix DPH. Verified independently with VTM DecoderApp.
    let sps = [&pps[..113], &[0xd0, 0x88, 0x40], &pps[114..]].concat();
    let ph = [
        &pps[..113],
        &[0x82],
        &pps[114..145],
        &[0x88, 6, 0x85, 0x30],
        &pps[147..2839],
    ]
    .concat();
    assert!(
        assemble(&sps)[0]
            .config()
            .sequence()
            .virtual_boundaries_present()
    );
    assert_eq!(
        assemble(&ph)[0]
            .picture_header()
            .ph_virtual_boundary_pos_y_minus1,
        [9]
    );
    for stream in [&pps[..], &overrides[..], &idle[..], &sps, &ph] {
        let frame = &assemble(stream)[0];
        let batch = VvcOutputOrder::default().observe(frame, ()).unwrap();
        DecodeSupport::default().advance(frame, &batch).unwrap();
        let pictures = alongside(stream, 4 * BUDGET);
        let pic = &pictures[0];
        assert_eq!(
            native_sha256(pic),
            "47907dab26dc0f5e4fe26c65db5878edbed4f0fa25b7eb92b95bda02242b3e61"
        );
        let map = pic.block_map().unwrap();
        assert_eq!(map.units().len(), 547);
        let last = map.at(1927, 1159).unwrap();
        assert_eq!(
            (
                last.slice_index,
                last.ctu_address,
                last.rect.width,
                last.rect.height
            ),
            (15, 159, 8, 8)
        );
        for (plane, offset, edge) in [
            (0, 62, [480, 480, 500, 500]),
            (1, 30, [492, 492, 512, 512]),
            (2, 30, [504, 504, 524, 524]),
        ] {
            assert_eq!(pic.rows(plane).next().unwrap()[offset..offset + 4], edge);
        }
    }
}

#[test]
fn unfiltered_columns_retain_reference_samples_after_a_failed_map_request() {
    let stream = include_bytes!("../../../vtm-wpp-slices-joint128-unfiltered-p.vvc");
    let pictures = alongside(stream, BUDGET);
    assert_eq!(
        trace_digest(&pictures, true),
        "5e322b0c914e2c9bd65c866e90d09c9ddc06d412d62ccf2960bfcc8f6be7e8c6"
    );
    assert_motion(&pictures[1], (0, 0), 0, 0, [64, 32]);
    let mut tiny = Decoder::with_block_maps(1);
    let mut replay = Decoder::with_block_maps(BUDGET);
    let frames = assemble(stream);
    assert_eq!(frames.len(), 4);
    for (i, frame) in frames.iter().enumerate() {
        let a = tiny.decode(frame).unwrap().unwrap();
        assert_eq!(a.block_map(), Err(BlockMapError::BudgetExceeded));
        let b = if i == 0 {
            replay.decode_without_block_map(frame)
        } else {
            replay.decode(frame)
        }
        .unwrap()
        .unwrap();
        if i != 0 {
            assert_eq!(b.block_map(), pictures[i].block_map());
        }
        for pic in [&a, &b, &pictures[i]] {
            assert_eq!(
                pic.hash_checks().collect::<Vec<_>>(),
                [HashCheck::Compared {
                    method: HashMethod::Md5,
                    y: true,
                    chroma: Some([true, true]),
                }]
            );
        }
    }
    check_termination(
        stream,
        0,
        391,
        "VVC slice 3, CABAC subset 1 at slice data RBSP byte 23, local CTU row 1",
        "byte_alignment_bit_equal_to_zero",
    );
}

#[test]
fn active_filters_never_fall_back_to_broken_joint_intra_prediction() {
    use codec_vvc::decode::DecodeError;
    // Real DBF with SPS x=64 and no suffix DPH. The native fallback
    // differs from VTM at 1,256,441 Y, 72,309 Cb and 91,955 Cr samples.
    let dbf = include_bytes!("../../../vtm-wpp-slices-joint128-closed.vvc");
    let bounded = [&dbf[..113], &[0xd0, 0x88, 0x40], &dbf[114..2843]].concat();
    let reason = "virtual boundaries in intra tile columns";
    let frame = &assemble(&bounded)[0];
    let batch = VvcOutputOrder::default().observe(frame, ()).unwrap();
    assert!(matches!(
        DecodeSupport::default().advance(frame, &batch),
        Err(DecodeError::Unsupported(r)) if r == reason
    ));
    for mut decoder in [Decoder::default(), Decoder::with_block_maps(4 * BUDGET)] {
        assert!(matches!(decoder.decode(frame), Err(DecodeError::Unsupported(r)) if r == reason));
    }
}

#[test]
fn isolated_columns_cannot_bypass_other_filter_or_height_limits() {
    use codec_vvc::decode::DecodeError;
    // Restore PPS deblocking in just the last SH. Omit the stale DPH.
    let overrides = include_bytes!("../../../vtm-slices-joint128-disable-sh.vvc");
    let mixed = [&overrides[..2500], &[0x6b], &overrides[2502..2552]].concat();
    for stream in [
        &mixed[..],
        &include_bytes!("../../../vtm-wpp-slices-joint128-only-sao.vvc")[..],
        &include_bytes!("../../../vtm-slices-joint128-unfiltered-tall.vvc")[..],
        &include_bytes!("../../../vtm-wpp-slices-joint128-closed-sao.vvc")[..],
        &include_bytes!("../../../vtm-wpp-slices-joint128-closed-alf.vvc")[..],
        &include_bytes!("../../../vtm-slices-joint128-closed-tall.vvc")[..],
    ] {
        let frame = &assemble(stream)[0];
        let batch = VvcOutputOrder::default().observe(frame, ()).unwrap();
        assert!(matches!(
            DecodeSupport::default().advance(frame, &batch),
            Err(DecodeError::Limit)
        ));
        for mut decoder in [Decoder::default(), Decoder::with_block_maps(4 * BUDGET)] {
            assert!(matches!(decoder.decode(frame), Err(DecodeError::Limit)));
        }
    }
}
