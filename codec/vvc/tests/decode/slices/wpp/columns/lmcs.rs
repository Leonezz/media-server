//! VTM 24.0. Joint-tree I slices, one 128-sample column per tile.
//! Disable DBF, SAO and ALF. DecoderApp verifies the remapped APS
//! variants separately, with their obsolete picture hashes removed.
use super::{
    BUDGET, BlockMapError, DecodeSupport, Decoder, HashCheck, HashMethod, VvcOutputOrder,
    alongside, assemble, check_termination, native_sha256, trace_digest,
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

#[test]
fn active_deblocking_cannot_take_the_unfiltered_lmcs_path() {
    for across in [false, true] {
        // VTM's PPS with DBF enabled and explicit beta and tC offsets.
        let mut stream = slice_tools(across, [true; 4], [true; 4]);
        stream.splice(133..135, [0x0c, 0x10, 0x59, 0x60, 0x20]);
        let frame = &assemble(&stream)[0];
        super::super::super::unsupported(frame, "filtered intra LMCS columns");
    }
}
