//! VTM 24.0, 10-bit 4:2:0 and 4:4:4, one rectangular slice.
//! Reference samples can straddle the current tile's bounds even with
//! the loop filters disabled across the tile edge.

use super::{
    BUDGET, BlockMapError, DecodeError, Decoder, InterMotion, TILE_CTU32_B, TILE_IMPLICIT_P,
    TILE_TB64_P, alongside, assemble, assert_motion, changed_samples, check_inter_tile_tail,
    check_rows, coded, native_sha256, replay_last_with_map, same_picture, trace_digest,
    without_suffix_sei_from,
};

// A checkerboard moves left by three and up by two samples. The P
// stream has six WPP subsets with explicit sizes. The B stream uses
// implicit sizes and enables TMVP. ALF_P has no row synchronization.
const WPP_P: &[u8] = include_bytes!("../../vtm-tile-wpp-motion-p.vvc");
const WPP_B: &[u8] = include_bytes!("../../vtm-tile-wpp-motion-b.vvc");
const ALF_P: &[u8] = include_bytes!("../../vtm-tile-alf-motion-p.vvc");

#[test]
fn prediction_reads_across_tiles_regardless_of_the_loop_filter_boundary() {
    for (bytes, entries, trace, hashes, (byte, mask), changes, isolated_hash) in [
        (
            WPP_P,
            &[3, 1, 7, 7, 16][..],
            "1c244f99e96753bcc23af828d7b60d54efcc0dae1c7a494ce04472105391a039",
            [
                "bb972e3bd0da02f3abbc23e676ea63ba22b911731955248987e936ed07951cee",
                "bbf796abe8fd9d5cf2bbf48f18c8882a5efb8044ecb8f64179c394bf910415f0",
                "9fdd099a6b6c1162419f94696311810d49c41485e2c8edbd6d634ddd48494237",
            ],
            (127, 128),
            [[753, 310, 310], [760, 391, 364], [764, 493, 473]],
            "ec1bf3e9179505b5c0e04b9bd91b4aa4294cd49fd288c34c16be86c60163f0a2",
        ),
        (
            WPP_B,
            &[][..],
            "542eb9c757d705573e30ff1ba38fa741e6815967b16c4e204af2a6ddadd584b7",
            [
                "a965c5c441082d7fde0abacfa34d13737436d42345c1f353e9214865ee678fc4",
                "deffd5e255b2bc2640bb314f06335e4fab55f2b0eb41cf9a3409ba1b297105bf",
                "9e5094752bbd6ec24e2fed3dd8b3c114da959b7d319de521d09247586cbbc161",
            ],
            (167, 8),
            [[326, 183, 176], [341, 199, 200], [377, 267, 250]],
            "04c1b432ecee6875517c7a41dfed435251e66693a9905c7de39167c171689b73",
        ),
        (
            ALF_P,
            &[][..],
            "75a51f6489f2c5cd533a46012f983a2eafd758bf6dd0b83520d26e48e8887bcc",
            [
                "0dbbfa9c37ce9006c3c40961f304496d50d933b742d36ef7baefff33333bd928",
                "cbc4903de20d2bf6c0ed26d3c273f31ebbe5683baddd2fc98dfefa25b28a3a7f",
                "81532a9f22bbb1672c9838b34c5117d9a4fda9d50f40ad40a9dd13efaa941ab0",
            ],
            (127, 8),
            [[764, 14, 23], [1700, 28, 41], [1985, 31, 39]],
            "bfc398fd48d65a8df0ba167c7bd8d356b8a87767050ccedf34ef863183396dbf",
        ),
    ] {
        let pictures = check_rows(bytes, entries, trace, hashes);
        let frames = assemble(bytes);
        assert!(
            !frames[0]
                .config()
                .sequence()
                .prefix
                .sps_ref_pic_resampling_enabled_flag
        );
        let last = replay_last_with_map(&frames, &pictures);
        if bytes == WPP_P {
            // A 64x64 CU reaches both adjacent tiles of the 144x144
            // reference. A later CU uses the second reference slot.
            assert_motion(&pictures[1], (64, 64), 0, 0, [48, 32]);
            assert_motion(&last, (104, 140), 1, 0, [272, -112]);
        } else if bytes == WPP_B {
            let cu = last.block_map().unwrap().at(32, 32).unwrap();
            assert_eq!((cu.rect.width, cu.rect.height), (32, 32));
            assert_eq!(
                cu.motion,
                InterMotion::Translational([Some(coded(0, 1, 48, 32)); 2])
            );
            assert_motion(&last, (32, 84), 1, 0, [96, -624]);
        } else {
            assert_motion(&pictures[1], (4, 0), 0, 0, [-76, 0]);
            assert_motion(&pictures[1], (16, 0), 0, 0, [1008, 160]);
        }
        let mut isolated = bytes.to_vec();
        isolated[byte] ^= mask;
        let controls = without_suffix_sei_from(&isolated, 0);
        assert_eq!(controls.len(), pictures.len());
        let mut observing = Decoder::with_block_maps(BUDGET);
        let mut plain = Decoder::default();
        for (i, frame) in controls.iter().enumerate() {
            let grid = frame.config().picture().grid.as_ref().unwrap();
            assert_eq!(grid.pps_loop_filter_across_tiles_enabled_flag, Some(false));
            let local = observing.decode(frame).unwrap().unwrap();
            same_picture(&local, &plain.decode(frame).unwrap().unwrap());
            assert_eq!(local.block_map(), pictures[i].block_map());
            assert_eq!(changed_samples(&pictures[i], &local), changes[i]);
            if i == 2 {
                assert_eq!(native_sha256(&local), isolated_hash);
            }
        }
    }
}

// VTM 24.0 low-delay P, 144x144, CTU 64, no WPP or SAO. All
// three pictures have an independently generated DPH.
const UNPARTITIONED: &[u8] = include_bytes!("../../vtm-tile-unpartitioned-p.vvc");

// One 144x144 SPS per stream. Replace PPS 0 at both P pictures
// (§7.4.3.5), switching between 1x1 and 2x2 tile layouts. Retain
// only the first DPH. Decode all three pictures afresh in VTM.
const SWITCH_IN: &[u8] = include_bytes!("../../vtm-tile-switch-in.vvc");
const SWITCH_OUT: &[u8] = include_bytes!("../../vtm-tile-switch-out.vvc");
const SWITCH_WPP: &[u8] = include_bytes!("../../vtm-tile-switch-wpp.vvc");

#[test]
fn replacing_a_pps_keeps_the_refresh_picture_dpb_owner() {
    for (stream, tiles, trace, hashes) in [
        (
            SWITCH_IN,
            [1, 4, 1],
            "17c9424bceace3559bb7d113449ecd65d498e4f56a4e70f50757c9e7b59ef93b",
            [
                "9373e61661f5185839a87e4003771699f2c4e5cc8e5cb690e4512a4897f219e5",
                "781c9901dd9afc0aa0df51361576824b8abba2a6b7de2ff9ffa3261bc053a47a",
                "948d6dabb53d1d69b98a94500440856854ca237b71a256388f930707f90692e5",
            ],
        ),
        (
            SWITCH_OUT,
            [4, 1, 4],
            "bc36b1cb7ecce5d350cbce2c2d12bbd07ce00cd5835008b988d20d04d2badffc",
            [
                "d1179048aaea62dd769188220db9654837aadfd01cd9ceafee30d57b75fd4459",
                "73d33daa4ef6bb7b3622bc69482cdd8353d9ff7ab14e249bd1324e1d568dbbbf",
                "04aea3eaff81266704d14fba0ba495260abf05158e5df2e3d8f2fffafe6d2389",
            ],
        ),
        (
            SWITCH_WPP,
            [1, 4, 1],
            "2ed8da66bd4b6f657c9fe6c1d020808ab9b72c1c54daff6c2d2f68f080907adf",
            [
                "512b89795760053c61155b622bee5e762815e4b4f3f90a5e27a83a1c383f64be",
                "7dc07d72d378d7bb26fe691f8c9ce609e701508bc6d7201c7e13fe11ca47a4d2",
                "d9d1e9651a3aef7ab52d5e42f6a2ad9a6dd017bf46e90571b6cacd6123893b35",
            ],
        ),
    ] {
        let frames = assemble(stream);
        let pictures = alongside(stream, BUDGET);
        assert_eq!(pictures.len(), hashes.len());
        for (i, frame) in frames.iter().enumerate() {
            let pps = frame.config().picture();
            assert_eq!(pps.prefix.pps_pic_parameter_set_id, 0);
            let [rect] = pps.grid.as_ref().unwrap().rectangular_slices() else {
                panic!("expected one rectangular slice");
            };
            assert_eq!(rect.width_in_tiles * rect.height_in_tiles, tiles[i]);
            assert_eq!(native_sha256(&pictures[i]), hashes[i]);
        }
        assert_eq!(trace_digest(&pictures[1..], true), trace);
        replay_last_with_map(&frames, &pictures);
    }
}

#[test]
fn an_unpartitioned_pps_can_be_replaced_before_the_first_tile_split() {
    // Same IDR and PPS id as SWITCH_IN. Use the VTM no-partition
    // SPS/PPS and replace that PPS again before the last picture.
    let switched = [
        &UNPARTITIONED[..133],
        &SWITCH_IN[135..437],
        &UNPARTITIONED[114..133],
        &SWITCH_IN[458..],
    ]
    .concat();
    let frames = assemble(&switched);
    assert!(frames[0].config().picture().grid.is_none());
    let grid = frames[1].config().picture().grid.as_ref().unwrap();
    let [rect] = grid.rectangular_slices() else {
        panic!("expected one rectangular slice")
    };
    assert_eq!((rect.width_in_tiles, rect.height_in_tiles), (2, 2));
    assert!(frames[2].config().picture().grid.is_none());

    let control = alongside(UNPARTITIONED, BUDGET);
    let pictures = alongside(&switched, BUDGET);
    assert_eq!(pictures.len(), 3);
    for (a, b) in control.iter().zip(&pictures) {
        // Both VTM runs reconstruct the same planes through POC 2.
        assert_eq!(native_sha256(a), native_sha256(b));
    }
    assert_eq!(
        trace_digest(&control[1..], true),
        "966677ccb70a27b7ab4b25eea92083e612a401db9bd9824cfefe3b1d5e30cec2"
    );
    assert_eq!(
        trace_digest(&pictures[1..], true),
        "17c9424bceace3559bb7d113449ecd65d498e4f56a4e70f50757c9e7b59ef93b"
    );
    replay_last_with_map(&frames, &pictures);
    check_inter_tile_tail(&switched, 434, 1, [3, 8, 0]);
    // No entry points and no PPS switch. The middle DPH still matches
    // after the final CABAC alignment zero is damaged.
    check_inter_tile_tail(UNPARTITIONED, 407, 1, [0, 0, 2]);
}

#[test]
fn a_single_entropy_subset_accepts_only_complete_zero_words_after_alignment() {
    // VTM accepts two escaped rbsp_cabac_zero_word values at POC 1
    // and rejects a second stop bit after the aligned slice.
    let insert = |padding: &[u8]| [&UNPARTITIONED[..408], padding, &UNPARTITIONED[408..]].concat();
    let padded = insert(&[0, 0, 3, 0, 0, 3]);
    let pictures = alongside(&padded, BUDGET);
    for (a, b) in alongside(UNPARTITIONED, BUDGET).iter().zip(&pictures) {
        same_picture(a, b);
        assert_eq!(a.block_map(), b.block_map());
    }
    let broken = assemble(&insert(&[0x80]));
    for mut decoder in [Decoder::default(), Decoder::with_block_maps(BUDGET)] {
        decoder
            .decode_without_block_map(&broken[0])
            .unwrap()
            .unwrap();
        let Err(DecodeError::Backend(error)) = decoder.decode(&broken[1]) else {
            panic!("expected a trailing byte error");
        };
        assert!(matches!(
            error.source().unwrap().downcast_ref::<DecodeError>(),
            Some(DecodeError::InconsistentPicture)
        ));
        assert!(matches!(
            decoder.decode(&broken[2]),
            Err(DecodeError::MissingReference)
        ));
    }
}

#[test]
fn native_tiles_keep_the_actual_reference_slots_after_an_unobserved_idr() {
    for (stream, trace) in [
        (
            TILE_IMPLICIT_P,
            "3bfc3618626674c0a6ca8997897c7e43a79c99cf3a2e09dd721ed1c39e1a81f3",
        ),
        (
            TILE_TB64_P,
            "5c26f21383f9c29a969f55b5ce9d27dec925a3efe1335c1486b6e00e458cde9f",
        ),
        (
            TILE_CTU32_B,
            "03a2325313487eeb4438d0783f6f9d63692b7fb20c3ba6fb1d9642c54f8540e4",
        ),
    ] {
        let pictures = alongside(stream, BUDGET);
        assert_eq!(trace_digest(&pictures[1..], true), trace);
        replay_last_with_map(&assemble(stream), &pictures);
    }
}

#[test]
fn one_sided_references_cannot_activate_optical_refinements() {
    // Low-delay B, 104x88, CTU 32. Both tools are enabled in the PH
    // but even the bi-predicted blocks refer only to earlier pictures.
    let bytes = include_bytes!("../../vtm-tile-refine-b.vvc");
    let frames = assemble(bytes);
    let pictures = check_rows(
        bytes,
        &[1; 5],
        "a132f1163d8a3ed00f539713c34e758fdd6a435e27502592cf86f1568fceb935",
        [
            "96971da5067bcf604659dc6063aa3c98bc3abfe39c359726abf56595b34a9c22",
            "96971da5067bcf604659dc6063aa3c98bc3abfe39c359726abf56595b34a9c22",
            "616db223d955bc12448053437daf628148d2b099ac9d7d55a9e167877f0e247a",
        ],
    );
    let mut order = codec_vvc::output::VvcOutputOrder::default();
    for (i, frame) in frames.iter().enumerate() {
        let batch = order.observe(frame, ()).unwrap();
        if i > 0 {
            let header = frame.picture_header();
            assert_eq!(header.ph_bdof_disabled_flag, Some(false));
            assert_eq!(header.ph_dmvr_disabled_flag, Some(false));
            for list in &batch.references[0].lists {
                let mut active = list.iter().filter(|r| r.active).peekable();
                assert!(active.peek().is_some());
                assert!(active.all(|r| r.source.poc().unwrap() < batch.poc));
            }
        }
    }
    replay_last_with_map(&frames, &pictures);
}

#[test]
fn a_later_picture_with_symmetric_references_keeps_both_refinements() {
    // VTM 24.0 random access, 64x64, four tiles, WPP. Two distinct
    // luma ramps at POC 0 and 2 and their rounded average at POC 1.
    // In the final PH switch off only BDOF, only DMVR, then both.
    let bytes = include_bytes!("../../vtm-tile-symmetric-refine-b.vvc");
    let pictures = alongside(bytes, BUDGET);
    assert_eq!(pictures[1].poc(), 2);
    assert_eq!(pictures[1].block_map().unwrap().units().len(), 59);
    assert_eq!(pictures[2].poc(), 1);
    assert_eq!(
        native_sha256(&pictures[2]),
        "a0c22a269b9b153056cdb8be26cb05b87df02c3e7aba24f5ece0db3731c0a598"
    );
    assert_eq!(pictures[2].block_map().unwrap().units().len(), 31);
    assert_eq!(
        trace_digest(&pictures, true),
        "7ae5df5e1945f18089287dbb941ebc56ec39c89d25ce8ef4e362ba7d6ceabfab"
    );
    replay_last_with_map(&assemble(bytes), &pictures);
    for (mask, changed, digest) in [
        (
            0x80,
            229,
            "f6de3535c2482568c1c0a8f8f0c85342828cf726e0ce4748fb5453b4771af6d8",
        ),
        (
            0x40,
            127,
            "488b9788a192e8088bc12cf89754a1f47d03db262eca037be5b5a01a76a2fb60",
        ),
        (
            0xc0,
            232,
            "e64b4c8ccf938319bb88da20f8095da56a043fe52309869898d9b9d231e63703",
        ),
    ] {
        let mut variant = *bytes;
        variant[1185] |= mask;
        let frames = without_suffix_sei_from(&variant, 2);
        let ph = frames[2].picture_header();
        assert_eq!(ph.ph_bdof_disabled_flag, Some(mask & 0x80 != 0));
        assert_eq!(ph.ph_dmvr_disabled_flag, Some(mask & 0x40 != 0));
        let mut support = codec_vvc::decode::DecodeSupport::default();
        let mut order = codec_vvc::output::VvcOutputOrder::default();
        let mut plain = Decoder::default();
        let mut observed = Decoder::with_block_maps(BUDGET);
        let mut tiny = Decoder::with_block_maps(1);
        for (i, frame) in frames.iter().enumerate() {
            let batch = order.observe(frame, ()).unwrap();
            support.advance(frame, &batch).unwrap();
            let pic = observed.decode(frame).unwrap().unwrap();
            same_picture(&pic, &plain.decode(frame).unwrap().unwrap());
            let limited = tiny.decode(frame).unwrap().unwrap();
            same_picture(&pic, &limited);
            if i == 2 {
                let lists = &batch.references[0].lists;
                assert_eq!(lists[0][0].source.poc(), Some(0));
                assert_eq!(lists[1][0].source.poc(), Some(2));
                assert_eq!(changed_samples(&pictures[2], &pic), [changed, 0, 0]);
                assert_eq!(native_sha256(&pic), digest);
                // DMVR and BDOF affect prediction samples without
                // rewriting the spatial CU motion in the block map.
                assert_eq!(pic.block_map(), pictures[2].block_map());
                assert_eq!(limited.block_map(), Err(BlockMapError::BudgetExceeded));
            }
        }
    }
}

#[test]
fn temporal_mvp_reads_both_refined_directions_after_an_unobserved_b_picture() {
    // VTM 24.0 random access, 64x64, CTU32, four tiles, QP 26.
    // Five linearly interpolated frames between two diagonal ramps.
    let stream = include_bytes!("../../vtm-tile-refined-tmvp-b.vvc");
    let frames = assemble(stream);
    let pictures = check_rows(
        stream,
        &[97, 116, 118],
        "59c17e8dedd1fd96186cb00bc7d2a3f247d94f7eb759012c0568a22172dc5254",
        [
            "aa7a79865897cb48c82806f3181c1a555a8caa24f845719d57518f0dee7637e1",
            "6dc9718ed692c9e2c9d7f185ac50b4696d8bbc8efbdd8313a10a7224b3f0ee97",
            "941812d9a4644300036e85f7fb4f7a1a352a85e31d7ea0a6318cbc5b0df8d3d4",
            "b32529a94ceb90c9aebbc08efa9b575829362f6ac931efe13ab594af9084dd65",
            "6fb91f5b98e7695c681e2652d6ed9b5b023b1de6d6ff1182d87e9f8b9f226128",
        ],
    );
    assert!(pictures.iter().map(|p| p.poc()).eq([0, 4, 2, 1, 3]));
    let field = pictures[2].block_map().unwrap();
    assert_eq!(
        field.at(48, 48).unwrap().motion,
        InterMotion::Translational([Some(coded(0, 0, -4, 0)), Some(coded(0, 4, 0, 0))])
    );

    // §§8.5.2.11–12. Both pictures select ColPic = POC 2. The
    // first 16x16 skip in tile 3 has no spatial merge candidate.
    // At (48,48) its DMVR field is L0 (-2,1), L1 (-2,-1), in
    // sixteenths. With NoBackwardPredFlag = 0, the direction is
    // sh_collocated_from_l0_flag. The two selectors yield opposite
    // horizontal signs after temporal scaling.
    let mut order = codec_vvc::output::VvcOutputOrder::default();
    let mut replay = Decoder::with_block_maps(BUDGET);
    for (i, frame) in frames.iter().enumerate() {
        let batch = order.observe(frame, ()).unwrap();
        if i < 3 {
            let bare = replay.decode_without_block_map(frame).unwrap().unwrap();
            same_picture(&pictures[i], &bare);
            assert_eq!(bare.block_map(), Err(BlockMapError::Disabled));
            continue;
        }
        let (list, dx) = if i == 3 { (1, -1) } else { (0, 1) };
        assert_eq!(
            frame.slices()[0].collocated_reference(frame.picture_header()),
            Some((list, 0))
        );
        assert_eq!(batch.references[0].collocated.unwrap().poc(), Some(2));
        let observed = replay.decode(frame).unwrap().unwrap();
        same_picture(&pictures[i], &observed);
        assert_eq!(observed.block_map(), pictures[i].block_map());
        let cu = observed.block_map().unwrap().at(32, 32).unwrap();
        assert!(cu.skip && cu.merge);
        let poc = observed.poc();
        assert_eq!(
            cu.motion,
            InterMotion::Translational([
                Some(coded(0, poc - 1, dx, 0)),
                Some(coded(0, poc + 1, -dx, 0))
            ])
        );
    }
}

#[test]
fn an_invalid_tile_tail_cannot_supply_a_reference() {
    // VTM rejects each modified byte in BinDecoder::finish.
    check_inter_tile_tail(TILE_IMPLICIT_P, 435, 1, [3, 8, 0]);
    check_inter_tile_tail(WPP_B, 1443, 1, [5, 58, 0]);
    check_inter_tile_tail(SWITCH_IN, 436, 1, [3, 8, 0]);
    check_inter_tile_tail(SWITCH_WPP, 454, 1, [5, 11, 0]);
}

// VTM 24.0, 10-bit 4:4:4, CTU32 with WPP. The first P uses
// ACT and a vertical quarter SBT. The B stream switches from two
// tiles to a single resampled CTU and back. The last stream filters
// across a 2×2 grid with partial CTUs at the right and bottom.
const ACT_SBT: &[u8] = include_bytes!("../../vtm-act-tile-wpp-sbt.vvc");
const ACT_RPR: &[u8] = include_bytes!("../../vtm-act-tile-wpp-rpr.vvc");
const ACT_FILTERED: &[u8] = include_bytes!("../../vtm-act-tile-wpp-filtered.vvc");

#[test]
fn wavefront_444_preserves_act_across_tile_and_reference_changes() {
    // Independent VTM block traces, each CU's ACT flag (including
    // inferred zeros), and the three native sample digests.
    for (stream, offsets, trace, flags, digests) in [
        (
            ACT_SBT,
            &[14, 1, 1][..],
            "9cd6b52e0a5da583bd4c2feb0643702ae9c0a348e6dd2b9cce480a9861b5aa60",
            ["1111", "1000", "0000"],
            [
                "3cf266a477ffd2ff3d79d150712b9cdda8faefe0bb0b83e7e4ba75e2953db7aa",
                "8c2ba944d8adc2cc0f0569073f7f679538cf0410b44aeba36c7720eddb4c7f98",
                "8c2ba944d8adc2cc0f0569073f7f679538cf0410b44aeba36c7720eddb4c7f98",
            ],
        ),
        (
            ACT_RPR,
            &[][..],
            "ba91fe8f37b56654af7a7020196468cc328f5abd2d14ded73947f40714eda5a5",
            ["0000", "1", "1111"],
            [
                "7c51de247f0943bcdb61765f04119ce5c176435256d2a7dda30ea505815c383e",
                "b2cc3a632dbb8d86d7db489df9539c3e4870f81d7bd7daf0d7c6c38a8b8d2729",
                "75ba77bcecbd14725d10dca7abfc83d31fe79348404a45ead3a2dd3813c329d0",
            ],
        ),
        (
            ACT_FILTERED,
            &[2, 1, 7, 3, 2, 2, 8][..],
            "2aa2c650aa55fef78663de467a4ba107a04ef08784d957b9443522675d6f7fdb",
            [
                "111111111111111111111111111111111111111111",
                "000000100100001000000000000000010010000001",
                "000000110110011011000000000000110100000001",
            ],
            [
                "e873817655013f77439a08339ddc4a97c61298bcab2c9929ac998e0187095453",
                "ee3e976f8c27f11975cf8efc84fd902739d779e8303412ae359f00a71bb5fd86",
                "4dd55e76ae8cde1ed8b8816116affdbfb04c547a19afabdcf682a3775382e902",
            ],
        ),
    ] {
        let pictures = check_rows(stream, offsets, trace, digests);
        let stripped = without_suffix_sei_from(stream, 0);
        let mut replay = Decoder::with_block_maps(BUDGET);
        for (i, (picture, flags)) in pictures.iter().zip(flags).enumerate() {
            let map = picture.block_map().unwrap();
            assert!(
                map.units()
                    .iter()
                    .map(|cu| b'0' + u8::from(cu.cu_act_enabled_flag))
                    .eq(flags.bytes())
            );
            let bare = if i == 2 {
                let last = replay.decode(&stripped[i]).unwrap().unwrap();
                assert_eq!(last.block_map().unwrap(), map);
                last
            } else {
                replay
                    .decode_without_block_map(&stripped[i])
                    .unwrap()
                    .unwrap()
            };
            assert_eq!(bare.hash_checks().count(), 0);
            assert_eq!(native_sha256(&bare), digests[i]);
        }
        if stream == ACT_RPR {
            let first = pictures[2].block_map().unwrap().at(0, 0).unwrap();
            assert_eq!(
                first.motion,
                InterMotion::Translational([Some(coded(0, 1, 0, 0)), Some(coded(1, 0, 0, 0))])
            );
            // The second row of tile zero ends before the next tile.
            super::check_intra_alignment(
                stream,
                107,
                [1, 3, 1],
                "byte_alignment_bit_equal_to_zero",
                [digests[1], digests[2]],
            );
        }
    }
    check_inter_tile_tail(ACT_SBT, 563, 1, [3, 19, 1]);
    check_inter_tile_tail(ACT_FILTERED, 2174, 1, [7, 32, 1]);
}
