//! VTM 24.0. Joint-tree I slices, one 128-sample column per tile.
//! DecoderApp verifies edited headers and APS variants separately,
//! with obsolete picture hashes removed.
use super::{
    BUDGET, BlockMapError, DecodeSupport, Decoder, HashCheck, HashMethod, VvcOutputOrder,
    alongside, assemble, check_bad_tail, check_termination, native_sha256, trace_digest,
};

const BINS: &[u8] = include_bytes!("../../../../vtm-wpp-slices-joint128-lmcs-bins.vvc");

#[test]
fn original_luma_cu_selects_the_scale_for_all_its_transform_blocks() {
    // The first APS uses delta widths +2 and +14 in bins 7 and 8.
    // The second alternates -15,+15. Using each dispatched TB's origin
    // in place of the CU at (128,128) corrupts the reference picture
    // and all three following P pictures, even in the first stream.
    let mut alternate = BINS.to_vec();
    alternate[143..153]
        .copy_from_slice(&[0x4f, 0xfb, 0xfe, 0xff, 0xbf, 0xef, 0xfb, 0xfe, 0xff, 0x89]);
    for (stream, hashes) in [
        (
            BINS,
            [
                "65fe90bad6b1c57df84ac85e521609d0e24f1a9296509c62c97009090451a4b2",
                "bf7ef2d3513a3c664a23ab480dec21caaa6947295089cd44f67ebe76a8180353",
                "50f013c008450ddb47ca88f39c63360ec0cda0d93285736518b391460b73ba96",
                "65d085a20a7a731233e27b314f43206e4b04cbb9da020dc2247e921f75edc434",
            ],
        ),
        (
            &alternate[..],
            [
                "ed51067728720345dd3cde41d67ebac88a7cbc3ad7e5e0317616d8b1f509ca2c",
                "dbb73e90e26d91be0e700425fa1841662a5e304cf6fe29118398f12e66307cef",
                "42f13dd40c20648f1f13601a2f2a0410516cfe6cec559fdb60504c261af8f42a",
                "6948a942aa4fd51c72f064ca0baac5f829097be0d9d3e40facb57eb12c399ba0",
            ],
        ),
    ] {
        let pictures = alongside(stream, BUDGET);
        assert_eq!(pictures.len(), hashes.len());
        let map = pictures[0].block_map().unwrap();
        assert_eq!(map.units().len(), 39);
        let cu = map.at(128, 128).unwrap();
        assert_eq!(
            (
                cu.rect.width,
                cu.rect.height,
                cu.ctu_address,
                cu.slice_index
            ),
            (128, 128, 5, 1)
        );
        assert!(std::ptr::eq(cu, map.at(255, 255).unwrap()));
        assert_eq!(
            trace_digest(&pictures[..1], true),
            "dbb195c9e3a9c2fb5794212dc2ecfe7914ef36101e74569885f915ba102a11ba"
        );
        let mut tiny = Decoder::with_block_maps(1);
        let mut cold = Decoder::with_block_maps(BUDGET);
        for (i, frame) in assemble(stream).iter().enumerate() {
            let a = tiny.decode(frame).unwrap().unwrap();
            let b = cold.decode_without_block_map(frame).unwrap().unwrap();
            if i == 0 {
                assert_eq!(a.block_map(), Err(BlockMapError::BudgetExceeded));
            }
            for pic in [&pictures[i], &a, &b] {
                assert_eq!(pic.hash_checks().count(), 0);
                assert_eq!(native_sha256(pic), hashes[i]);
            }
        }
    }
}

#[test]
fn each_slice_owns_its_inverse_map_and_residual_scale() {
    // Keep the first AU, changing only sh_lmcs_used_flag in selected
    // columns or ph_chroma_residual_scale_flag for the picture.
    for (used, chroma, expected) in [
        (
            [true, false, true, false],
            true,
            "2b6c5edfcbab2ca30f56edcc51765b2b0f2623fa8d3418dca82ded6bbf6bf128",
        ),
        (
            [false, true, false, true],
            true,
            "fa5a9a82d2a164ad476d7da56db18fc8de788c3ddf1f20d059e165758053f2ca",
        ),
        (
            [true; 4],
            false,
            "5ada2baebb419e027812c5afbdc0794425d23ee11053184922f4b259bb431336",
        ),
        (
            [false; 4],
            true,
            "58024cec258f25aecd918d9545b010a930fee15167bf44f9f55104a087b22907",
        ),
    ] {
        let mut stream = BINS[..439].to_vec();
        if !chroma {
            stream[161] ^= 0x80;
        }
        for (offset, enabled) in [168, 240, 300, 372].into_iter().zip(used) {
            if !enabled {
                stream[offset] ^= 8;
            }
        }
        let frame = &assemble(&stream)[0];
        assert_eq!(
            frame.picture_header().ph_chroma_residual_scale_flag,
            Some(chroma)
        );
        assert!(
            frame
                .slices()
                .iter()
                .map(|s| s.sh_lmcs_used_flag)
                .eq(used.map(Some))
        );
        let batch = VvcOutputOrder::default().observe(frame, ()).unwrap();
        DecodeSupport::default().advance(frame, &batch).unwrap();
        let pictures = alongside(&stream, BUDGET);
        assert_eq!(native_sha256(&pictures[0]), expected);
        assert_eq!(
            trace_digest(&pictures, true),
            "dbb195c9e3a9c2fb5794212dc2ecfe7914ef36101e74569885f915ba102a11ba"
        );
    }
}

#[test]
fn scaling_respects_column_boundaries_local_chroma_and_partial_edges() {
    // First stream has no CU exceeding 64. The 392x264 TB32 picture
    // includes 70 ISP blocks and 89 local chroma CUs. The last stream
    // uses 8-bit samples, hashed as the native u16 values here.
    let small = include_bytes!("../../../../vtm-wpp-slices-joint128-lmcs-small.vvc");
    let split = include_bytes!("../../../../vtm-wpp-slices-joint128-lmcs-tb32.vvc");
    let eight = include_bytes!("../../../../vtm-wpp-slices-joint128-lmcs8.vvc");
    for (stream, count, pixels, leaves) in [
        (
            &small[..],
            12,
            "fe1cd8d181a2fac0db567d7676b895faafd85fbdda3bb08b766a604da85e1d6f",
            "5953d2839149f517cbab596f40d92e5d53f5cf5707f8132f6b50b7f71c26649f",
        ),
        (
            &split[..],
            525,
            "aa2b768eb0d3a38110944e65d8095856baf662f21b0fac7bc8432abeafc0c615",
            "1f10fb6e9027d0213c3e588049be77f05a2b4339f8f7fd27e9417b4c43e0e97f",
        ),
        (
            &eight[..],
            207,
            "0431db3c4f1da304f35fc38ec72220490b9af3a5d675968d9f472fb29a628479",
            "af69cee4e049a2af19f1bf10ff5d21a4412ddbf3503e38632ad601cff44a89f9",
        ),
    ] {
        let pictures = alongside(stream, BUDGET);
        let pic = &pictures[0];
        assert_eq!(
            pic.hash_checks().collect::<Vec<_>>(),
            [HashCheck::Compared {
                method: HashMethod::Md5,
                y: true,
                chroma: Some([true, true]),
            }]
        );
        assert_eq!(native_sha256(pic), pixels);
        assert_eq!(pic.block_map().unwrap().units().len(), count);
        assert_eq!(trace_digest(&pictures, true), leaves);
    }
    check_termination(
        split,
        0,
        4600,
        "VVC slice 3, CABAC subset 1 at slice data RBSP byte 83, local CTU row 1",
        "byte_alignment_bit_equal_to_zero",
    );
}

#[test]
fn direct_lmcs_columns_reach_the_uhd_work_limit() {
    // First stream is ordinary VTM output. The UHD stream uses
    // Level 6.3, the first test's APS and an active PH chroma scale.
    let lmcs = include_bytes!("../../../../vtm-wpp-slices-joint128-only-lmcs.vvc");
    let uhd = include_bytes!("../../../../vtm-wpp-slices-joint128-lmcs-uhd.vvc");
    for (stream, end, count, expected) in [
        (
            &lmcs[..],
            (1927, 1159, 15, 159),
            556,
            "64e343ca4890f4c31ffe9569382824d628ee3fa71cf5af7b88c986bf25d28bfa",
        ),
        (
            &uhd[..],
            (3839, 2159, 29, 509),
            1965,
            "17430d9c88bf687f65b2527b2948e49eb755c25730cd0ed075c24defed9008dc",
        ),
    ] {
        let frame = &assemble(stream)[0];
        let batch = VvcOutputOrder::default().observe(frame, ()).unwrap();
        DecodeSupport::default().advance(frame, &batch).unwrap();
        let pictures = alongside(stream, 16 * BUDGET);
        let pic = &pictures[0];
        assert_eq!(native_sha256(pic), expected);
        let map = pic.block_map().unwrap();
        assert_eq!(map.units().len(), count);
        let last = map.at(end.0, end.1).unwrap();
        assert_eq!((last.slice_index, last.ctu_address), (end.2, end.3));
    }
}

const MATRICES: &[u8] = include_bytes!("../../../../vtm-wpp-slices-joint128-lmcs-lists.vvc");

// VTM 24.0, 512x384. The LMCS and scaling-list APSs are both
// numbered zero. Drop the DPH before changing which slices use them.
fn slice_tools(across: bool, lmcs: [bool; 4], lists: [bool; 4]) -> Vec<u8> {
    let mut stream = MATRICES[..646].to_vec();
    if across {
        stream[128] ^= 0x10;
    }
    for (i, byte) in [307, 399, 469, 559].into_iter().enumerate() {
        if !lmcs[i] {
            stream[byte] ^= 8;
        }
        if !lists[i] {
            stream[byte] ^= 4;
        }
    }
    stream
}

#[test]
fn direct_columns_select_same_numbered_aps_by_type_and_slice() {
    let all = [true; 4];
    let even = [true, false, true, false];
    for (lmcs, lists, expected) in [
        (
            all,
            all,
            "2b2024373bea0f2bfea4e053e3e432b5355186a77408ca0528e7baf2ed94e1c1",
        ),
        (
            all,
            even,
            "eebca2b384f0dd06320646fc95df1899563d67156bbfab61859b75bcf0863fa9",
        ),
        (
            [false, true, false, true],
            even,
            "743690ef4abbb68c90c45e77b9217cc8f597413371bb046ed5ef0306d50f456f",
        ),
        (
            all,
            [false; 4],
            "6224121a789b08fb50fff58485403e81b3d47d80bc6ff8491c819cb1a6ab5e78",
        ),
    ] {
        for across in [false, true] {
            let stream = slice_tools(across, lmcs, lists);
            let frame = &assemble(&stream)[0];
            let pps = frame.config().picture().grid.as_ref().unwrap();
            assert_eq!(pps.pps_loop_filter_across_tiles_enabled_flag, Some(true));
            assert_eq!(pps.pps_loop_filter_across_slices_enabled_flag, Some(across));
            assert_eq!(frame.picture_header().ph_lmcs_aps_id, Some(0));
            assert_eq!(frame.picture_header().ph_scaling_list_aps_id, Some(0));
            for (i, sh) in frame.slices().iter().enumerate() {
                assert_eq!(sh.sh_lmcs_used_flag, Some(lmcs[i]));
                assert_eq!(sh.sh_explicit_scaling_list_used_flag, Some(lists[i]));
            }
            let batch = VvcOutputOrder::default().observe(frame, ()).unwrap();
            DecodeSupport::default().advance(frame, &batch).unwrap();
            let pictures = alongside(&stream, BUDGET);
            assert_eq!(native_sha256(&pictures[0]), expected);
            assert_eq!(
                trace_digest(&pictures, true),
                "31f17cecaf49a26d8440aa0ee949a53683dea97fe501753dc1eb9ed1b9d0a4e7"
            );
        }
    }

    // Without WPP both permissions can also be enabled. There are
    // no active loop filters and no neighbour reads across columns.
    let plain = include_bytes!("../../../../vtm-slices-joint128-lmcs-open.vvc");
    let pictures = alongside(plain, BUDGET);
    assert_eq!(
        native_sha256(&pictures[0]),
        "1fc2c71e58bf415d1528d124b1f19a7ac27dd7e09a8a59619827aa6866eee7f6"
    );
    assert_eq!(
        trace_digest(&pictures, true),
        "dbb195c9e3a9c2fb5794212dc2ecfe7914ef36101e74569885f915ba102a11ba"
    );
}

// Replace the disabled DBF syntax with VTM's active PPS fields,
// including its explicit luma and chroma beta and tC offsets.
fn enable_dbf(stream: &mut Vec<u8>, offset: usize) {
    assert_eq!(stream[offset..offset + 2], [0x80, 0x80]);
    stream.splice(offset..offset + 2, [0x0c, 0x10, 0x59, 0x60, 0x20]);
}

#[test]
fn columns_map_before_deblocking_with_the_current_slices_qp() {
    // The four VTM encodes have identical parameter sets and PH.
    // Combine one complete VCL from each IntraQPOffset setting.
    // DecoderApp verifies all variants without a picture hash.
    let source = include_bytes!("../../../../vtm-wpp-slices-joint128-lmcs-qp.vvc");
    for (dbf, across, expected) in [
        (
            false,
            false,
            "9c95785bb937350a8566597a4e615b91e3e321fbe2fd50e623d0865b69565808",
        ),
        (
            true,
            false,
            "dec24f35c75d97d5329cd76f66988825da3de539a994715607d50d89dae15b13",
        ),
        (
            true,
            true,
            "7a9442e10e98a7ccd6d2af592c9ba07e8dde64c6e3cfbacf8fbd48a4a4745092",
        ),
    ] {
        let mut stream = source.to_vec();
        if across {
            stream[128] ^= 0x10;
        }
        if !dbf {
            stream.splice(133..138, [0x80, 0x80]);
        }
        let frame = &assemble(&stream)[0];
        let batch = VvcOutputOrder::default().observe(frame, ()).unwrap();
        DecodeSupport::default().advance(frame, &batch).unwrap();
        let pictures = alongside(&stream, BUDGET);
        let pic = &pictures[0];
        assert_eq!(native_sha256(pic), expected);
        assert_eq!(
            trace_digest(&pictures, true),
            "42875d4f790717ba6755e4b008da6972cea123f96028fa4d5c1774e7707efd13"
        );
        for cu in pic.block_map().unwrap().units() {
            let qp = [25, 27, 31, 33][cu.slice_index];
            assert_eq!((cu.slice_qp_y, cu.qp_y), (qp, qp));
        }
    }
}

#[test]
fn filtered_columns_keep_distinct_scaling_and_lmcs_selections() {
    let all = [true; 4];
    for (across, lmcs, lists, hash) in [
        (
            false,
            all,
            all,
            "995908f8e8a0a75bf6ced7a2634016365c3b9abb680ff3311632a70f1c065814",
        ),
        (
            true,
            all,
            all,
            "4e6f934f61e0bc6348f4aadc86606471180518f3052d9e86321e5d6da4344edc",
        ),
        (
            true,
            [false, true, false, true],
            [true, false, true, false],
            "01cc6764f1be754bd07c3e82678d506a67943b2a95db7bf9d988e1ecd0ddd7cb",
        ),
    ] {
        let mut stream = slice_tools(across, lmcs, lists);
        enable_dbf(&mut stream, 133);
        let pictures = alongside(&stream, BUDGET);
        assert_eq!(native_sha256(&pictures[0]), hash);
        assert_eq!(
            trace_digest(&pictures, true),
            "31f17cecaf49a26d8440aa0ee949a53683dea97fe501753dc1eb9ed1b9d0a4e7"
        );
    }
}

#[test]
fn mapped_columns_keep_implicit_transforms_before_fixed_and_adaptive_filters() {
    // Original failing VTM 24.0 stream. Active SAO flags, no nonzero
    // offsets. ALF changes 44677 Y, 12930 Cb and 12257 Cr samples.
    let stream = include_bytes!("../../../../vtm-wpp-slices-joint128-lmcs-filters.vvc");
    for bytes in [&stream[..], &stream[..486]] {
        let pictures = alongside(bytes, BUDGET);
        assert_eq!(
            pictures[0].hash_checks().count(),
            usize::from(bytes.len() > 486)
        );
        assert_eq!(
            native_sha256(&pictures[0]),
            "e9682ce6c3bd2f5a6ed76f4d526762023dedc61e83f4e3cd5b99d4b6d2f6381a"
        );
        assert_eq!(
            trace_digest(&pictures, true),
            "dbb195c9e3a9c2fb5794212dc2ecfe7914ef36101e74569885f915ba102a11ba"
        );
    }
}

const FILTERS_PH: &[u8] = include_bytes!("../../../../vtm-wpp-slices-joint128-lmcs-ccalf-ph.vvc");
const FILTERS_SH: &[u8] = include_bytes!("../../../../vtm-slices-joint128-lmcs-ccalf.vvc");
const FILTERED_I: &str = "79e9b901637f9c47e7a08bbea02d1bc3a3eccd3ec2c6ea328c9627ea13292ed7";
const FILTERED_P: &str = "34d7472d02007b70bd4962899eef080094e981725304e7876ba43335f6490bb0";

#[test]
fn mapped_edges_use_one_boundary_for_sao_alf_and_cross_component_alf() {
    // VTM 24.0, 392x264, MinCbSizeY 8, MaxTbSizeY 32. D_REC_CB_*_LF
    // and *_SAO show 17137 / 6434 / 6422 changed samples before ALF
    // on the closed PH picture. The SH stream has no WPP and no DBF.
    // Changing only its PPS slice permission alters 306 / 205 / 204
    // samples after SAO and 1615 / 1424 / 1421 after ALF and CC-ALF.
    for (original, end, ph, closed, open) in [
        (
            &FILTERS_PH[..4803],
            4745,
            true,
            FILTERED_I,
            "6b05d58ab758bd5b2851f385739df0fa5c7a6bee047690f9f1460c76b06e70fd",
        ),
        (
            FILTERS_SH,
            4722,
            false,
            "9ad40ce457ec208aa0e5ce1a0b6d0855ce74479dc39d4347df8d432ae65bb1ba",
            "8aca00596f18d468a9cdd6f77a32e528dc50ba88ae160c8af36f8696adc8bb31",
        ),
    ] {
        // Drop the suffix DPH for both edited pictures.
        let mut flipped = original[..end].to_vec();
        flipped[129] ^= 0x40;
        let mut isolated = original[..end].to_vec();
        isolated[127] ^= 0x20;
        isolated[129] |= 0x40;
        for (stream, tile, slice) in [
            (original, true, !ph),
            (&flipped, true, ph),
            (&isolated, false, true),
        ] {
            let frame = &assemble(stream)[0];
            let pps = frame.config().picture();
            let grid = pps.grid.as_ref().unwrap();
            assert_eq!(grid.pps_loop_filter_across_tiles_enabled_flag, Some(tile));
            assert_eq!(grid.pps_loop_filter_across_slices_enabled_flag, Some(slice));
            assert_eq!(pps.pps_deblocking_filter_disabled_flag, Some(!ph));
            assert_eq!(pps.pps_sao_info_in_ph_flag, Some(ph));
            assert_eq!(pps.pps_alf_info_in_ph_flag, Some(ph));
            let header = frame.picture_header();
            for sh in frame.slices() {
                assert_eq!(sh.sh_lmcs_used_flag, Some(true));
                assert_eq!(
                    sh.sh_alf_cc_cb_aps_id.or(header.ph_alf_cc_cb_aps_id),
                    Some(7)
                );
                assert_eq!(
                    sh.sh_alf_cc_cr_aps_id.or(header.ph_alf_cc_cr_aps_id),
                    Some(7)
                );
            }
            let batch = VvcOutputOrder::default().observe(frame, ()).unwrap();
            DecodeSupport::default().advance(frame, &batch).unwrap();
            let pictures = alongside(stream, BUDGET);
            assert_eq!(
                pictures[0].hash_checks().count(),
                usize::from(stream.len() > end)
            );
            assert_eq!(
                native_sha256(&pictures[0]),
                if tile && slice { open } else { closed }
            );
            assert_eq!(
                trace_digest(&pictures, true),
                "11aa21aaefb537c2a6e0ae5f4c84e2d753a4cc60eb74e85631575b688aeec014"
            );
        }
    }

    // Extra virtual boundary at x=96. The tile edges alone no longer
    // describe the available EO neighbours, even without deblocking.
    let mut virtual_edge = FILTERS_SH[..4722].to_vec();
    virtual_edge.splice(112..114, [0x5a, 0x19, 8]);
    let frame = &assemble(&virtual_edge)[0];
    assert!(frame.config().sequence().virtual_boundaries_present());
    super::super::super::unsupported(frame, "filtered intra LMCS columns");
}

#[test]
fn filtered_ph_columns_become_references_only_after_the_last_valid_subset() {
    // Repeat the PPS before the dependent P to restore SH signalling.
    // The VTM 24.0 encoder reconstructions are unchanged by relocating
    // the first picture's common parameters to its PH.
    let units = assemble(FILTERS_PH);
    assert_eq!(units.len(), 2);
    assert_eq!(
        units[1].config().picture().pps_alf_info_in_ph_flag,
        Some(false)
    );
    let mut cold = Decoder::with_block_maps(BUDGET);
    let mut tiny = Decoder::with_block_maps(1);
    for (frame, hash) in units.iter().zip([FILTERED_I, FILTERED_P]) {
        let bare = cold.decode_without_block_map(frame).unwrap().unwrap();
        let small = tiny.decode(frame).unwrap().unwrap();
        for pic in [&bare, &small] {
            assert_eq!(native_sha256(pic), hash);
        }
    }
    check_termination(
        FILTERS_PH,
        0,
        4729,
        "VVC slice 3, CABAC subset 1 at slice data RBSP byte 93, local CTU row 1",
        "byte_alignment_bit_equal_to_zero",
    );
    // Restore VTM's original PH, with CC-ALF disabled despite coded
    // CC-ALF CTU decisions. DecoderApp rejects the first row as well.
    let invalid = [&FILTERS_PH[..251], &[0x92, 0x70], &FILTERS_PH[254..]].concat();
    check_bad_tail(
        FILTERS_PH,
        &invalid,
        0,
        "VVC slice 0, CABAC subset 0 at slice data RBSP byte 0, local CTU row 0",
        Some("end_of_subset_one_bit"),
    );
}

#[test]
fn max_tb32_survives_the_switch_from_filtered_columns_to_native_p_slices() {
    // VTM 24.0, original SH signalling. POC 2 reads tu_y_coded_flag
    // for each TU of a 64x16 inter CU. At POC 3, the second TB of the
    // intra CU at (320,112) needs the first TB's left samples for CCLM.
    let stream = include_bytes!("../../../../vtm-wpp-slices-joint128-lmcs-p.vvc");
    let hashes = [
        FILTERED_I,
        FILTERED_P,
        "35e81cd13696237653124a3867e7c272182710542b985a58f0d22936ff13a2c7",
        "e8d4bcd34e38e3a021abdca83269e029be1b23e039118e15d53399383a2e8f3a",
    ];
    let pictures = alongside(stream, BUDGET);
    assert_eq!(pictures.len(), hashes.len());
    assert_eq!(pictures[0].block_map().unwrap().units().len(), 229);
    let frames = crate::blocks::without_suffix_sei_from(stream, 0);
    assert_eq!(frames.len(), hashes.len());
    let mut replay = Decoder::with_block_maps(1);
    for (i, frame) in frames.iter().enumerate() {
        let pic = &pictures[i];
        assert!(pic.hash_checks().eq([HashCheck::Compared {
            method: HashMethod::Md5,
            y: true,
            chroma: Some([true, true]),
        }]));
        let bare = replay.decode_without_block_map(frame).unwrap().unwrap();
        assert_eq!(bare.hash_checks().count(), 0);
        for picture in [pic, &bare] {
            assert_eq!(native_sha256(picture), hashes[i]);
        }
    }
}

#[test]
fn mapped_edges_keep_isp_chroma_and_partial_columns() {
    // Same CABAC payloads as the unfiltered tests. Use VTM's
    // corresponding PPS with active DBF and remove the old DPH.
    let mut tb32 =
        include_bytes!("../../../../vtm-wpp-slices-joint128-lmcs-tb32.vvc")[..4615].to_vec();
    tb32.splice(132..134, [0xc8, 0x30, 0x41, 0x65, 0x80, 0x80]);
    let mut eight =
        include_bytes!("../../../../vtm-wpp-slices-joint128-lmcs8.vvc")[..2204].to_vec();
    eight.splice(130..132, [0x41, 0x82, 0x0b, 0x2c, 4]);
    let mut small =
        include_bytes!("../../../../vtm-wpp-slices-joint128-lmcs-small.vvc")[..226].to_vec();
    small.splice(131..133, [0x41, 0x82, 0x0b, 0x2c, 4]);
    for (bytes, count, hash) in [
        (
            &tb32,
            525,
            "2cdce5434d2190fc150d21aa4d1c0cb6103c1be97591494c4ae9e1890c6d4578",
        ),
        (
            &eight,
            207,
            "6b4d0385692b4dae9012a2692983cb0f8b39b80b83c4e942e8d4cd3e4c573ab9",
        ),
        (
            &small,
            12,
            "ae8cbdd351e514c0aac739a5288bb943d5b10f2090fe869340e68a577d447d63",
        ),
    ] {
        let pictures = alongside(bytes, BUDGET);
        assert_eq!(native_sha256(&pictures[0]), hash);
        assert_eq!(pictures[0].block_map().unwrap().units().len(), count);
    }
    // VTM changes 9517 bytes when permitting the cross-column edges.
    tb32[128] ^= 0x40;
    assert_eq!(
        native_sha256(&alongside(&tb32, BUDGET)[0]),
        "0fb0f1fae352cb569d1c7f11beb9c4c6ae67328de1fc60cfb9de398fcf18e0aa"
    );
}

#[test]
fn only_the_completed_mapped_and_filtered_picture_becomes_a_reference() {
    let mut stream = BINS.to_vec();
    stream[128] ^= 0x10;
    for i in [240, 372] {
        stream[i] ^= 8;
    }
    enable_dbf(&mut stream, 133);
    let pictures = alongside(&stream, BUDGET);
    let mut tiny = Decoder::with_block_maps(1);
    let mut replay = Decoder::with_block_maps(BUDGET);
    let expected = [
        "0d4d078b00edf1a1ebf080b86b840a1ac34f5a0b51ba4a74a8874ab89c5c2c36",
        "6161a0e7f4e732cc7985a63be9172cf3e851b2f93db5e44b5b6e2e48cece8e90",
        "58cbe793b4f7ccdedbc1e48317706ef63ee93c0729af8ac7e49e3c798fbf5f9a",
        "bc4f8b553c8107fb41ad0b619bf2d6c770c4b44583fb882b7274a5176bca921c",
    ];
    assert_eq!(pictures.len(), expected.len());
    for (i, frame) in assemble(&stream).iter().enumerate() {
        let a = tiny.decode(frame).unwrap().unwrap();
        let b = replay.decode_without_block_map(frame).unwrap().unwrap();
        if i == 0 {
            assert_eq!(a.block_map(), Err(BlockMapError::BudgetExceeded));
        }
        for pic in [&pictures[i], &a, &b] {
            assert_eq!(native_sha256(pic), expected[i]);
        }
    }
    check_termination(
        &stream,
        0,
        422,
        "VVC slice 3, CABAC subset 1 at slice data RBSP byte 24, local CTU row 1",
        "byte_alignment_bit_equal_to_zero",
    );
}

#[test]
fn mapped_columns_keep_the_uhd_work_bound_with_real_deblocking() {
    let mut stream = include_bytes!("../../../../vtm-wpp-slices-joint128-lmcs-uhd.vvc").to_vec();
    stream[140] ^= 0x10;
    enable_dbf(&mut stream, 145);
    let frame = &assemble(&stream)[0];
    let batch = VvcOutputOrder::default().observe(frame, ()).unwrap();
    DecodeSupport::default().advance(frame, &batch).unwrap();
    let pic = &alongside(&stream, 16 * BUDGET)[0];
    assert_eq!(
        native_sha256(pic),
        "bc20d5f8b49ba6da11e62d2f08b62dce76c939ce4ed4168b4e90acc3266a1917"
    );
    assert_eq!(pic.block_map().unwrap().units().len(), 1965);
}

#[test]
fn larger_minimum_blocks_keep_the_original_leaves_and_bound_the_filter_views() {
    // WPP, TB32, 42 ISP blocks. The last column and row in this
    // 392x264 picture are each only eight samples thick. The second
    // stream has no row restarts and allows DBF across full tiles.
    let wpp = include_bytes!("../../../../vtm-wpp-slices-joint128-lmcs-min8.vvc");
    let plain = include_bytes!("../../../../vtm-slices-joint128-lmcs-min8.vvc");
    let min16 = include_bytes!("../../../../vtm-wpp-slices-joint128-lmcs-min16.vvc");
    // 416x288, no WPP and four ISP blocks. The final WPP stream
    // uses MinCbSizeY 64 and MaxTbSizeY 32. Each 128x128 CU has
    // sixteen implicit luma TBs and still owns just one scale.
    let min32 = include_bytes!("../../../../vtm-slices-joint128-lmcs-min32.vvc");
    let min64 = include_bytes!("../../../../vtm-wpp-slices-joint128-lmcs-min64.vvc");
    for (stream, min_cb, count, at, size, hash, trace) in [
        (
            &wpp[..],
            8,
            287,
            (391, 263),
            8,
            "c4d400a2edec508745a35abb121c038fe41123823b0b43df1a96603abb6f1510",
            "7f27a8b9e978ba44501a420bb155644f3d8e646ea8dffd0d0464dded055748ca",
        ),
        (
            &plain[..],
            8,
            39,
            (128, 128),
            128,
            "9677e0519417e2308f2a5fc7a8cea059987e523add2ad2dc3bac42cf3979152e",
            "dbb195c9e3a9c2fb5794212dc2ecfe7914ef36101e74569885f915ba102a11ba",
        ),
        (
            &min16[..],
            16,
            39,
            (128, 128),
            128,
            "227e4bb21df1a7e22cfce3e4fddf0e00b2fa1ce14d6ef1212e1a588f696c3faa",
            "dbb195c9e3a9c2fb5794212dc2ecfe7914ef36101e74569885f915ba102a11ba",
        ),
        (
            &min32[..],
            32,
            50,
            (415, 287),
            32,
            "3227a427522a90701914646afee31b1b1469d7fd05531a967c9b9fb521da477e",
            "4899a8fede3542ee508a329a496efdf5e5f26c85b2e537aa6a00d649c026db0d",
        ),
        (
            &min64[..],
            64,
            32,
            (128, 128),
            128,
            "d85c5ba82a299641afbd45b1e4e4e9fec1f0b3ad15774a76ac8abdc621c05347",
            "7c1cbb0c6c2d223d01a5888d88ea92fb64bc2e09d522ec703658a310fe3557cc",
        ),
    ] {
        let frame = &assemble(stream)[0];
        let seq = frame.config().sequence();
        assert_eq!(4 << seq.sps_log2_min_luma_coding_block_size_minus2, min_cb);
        let batch = VvcOutputOrder::default().observe(frame, ()).unwrap();
        DecodeSupport::default().advance(frame, &batch).unwrap();
        let pictures = alongside(stream, BUDGET);
        let pic = &pictures[0];
        assert_eq!(
            pic.hash_checks().collect::<Vec<_>>(),
            [HashCheck::Compared {
                method: HashMethod::Md5,
                y: true,
                chroma: Some([true, true])
            }]
        );
        assert_eq!(native_sha256(pic), hash);
        assert_eq!(trace_digest(&pictures, true), trace);
        let map = pic.block_map().unwrap();
        assert_eq!(map.units().len(), count);
        let cu = map.at(at.0, at.1).unwrap();
        assert_eq!((cu.rect.width, cu.rect.height), (size, size));
    }
    check_termination(
        wpp,
        0,
        4663,
        "VVC slice 3, CABAC subset 1 at slice data RBSP byte 94, local CTU row 1",
        "byte_alignment_bit_equal_to_zero",
    );
    check_termination(
        min64,
        0,
        4811,
        "VVC slice 3, CABAC subset 1 at slice data RBSP byte 502, local CTU row 1",
        "byte_alignment_bit_equal_to_one",
    );
    // The previous native fallback silently returned other pixels
    // when the decoded picture hash was absent.
    let without_hash = &alongside(&min16[..442], BUDGET)[0];
    assert!(without_hash.hash_checks().next().is_none());
    assert_eq!(
        native_sha256(without_hash),
        "227e4bb21df1a7e22cfce3e4fddf0e00b2fa1ce14d6ef1212e1a588f696c3faa"
    );
}
