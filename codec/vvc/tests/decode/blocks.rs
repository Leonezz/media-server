use super::{GDR_P, VTM, VVENC, assemble, assert_motion, native_sha256, refresh, rpr};
use codec_vvc::{
    VvcAccessUnit, VvcAccessUnitAssembler, VvcNalUnit, VvcNaluType,
    decode::{
        BlockMap, BlockMapError, DecodeError, Decoder, HashCheck, HashError, HashMethod,
        InterMotion, Mode, Picture, Rect, Translation, UniMode, UniPlane, UniWeight,
    },
    output::VvcReferenceSource,
};
use sha2::{Digest, Sha256};

#[path = "blocks/act.rs"]
mod act;
#[path = "blocks/native_tiles.rs"]
mod native_tiles;

// Six synthetic 188x90 8-bit 4:2:0 pictures (moving 9x13 checkerboard
// beside a gradient). VVenC 1.14.0 --preset faster -t 1 -q 28 -r 24
// -dph 1 --additional ALF=0:CCALF=0:DualITree=0:CTUSize=128:ConformanceWindowMode=1:IBC=0
const CROPPED: &[u8] = include_bytes!("../vvenc-cu.vvc");
const BUDGET: usize = 256 * 1024;

fn same_picture(plain: &Picture, observed: &Picture) {
    assert_eq!(plain.poc(), observed.poc());
    assert_eq!(plain.size(), observed.size());
    assert_eq!(plain.bit_depth(), observed.bit_depth());
    assert_eq!(plain.chroma_format(), observed.chroma_format());
    assert!(plain.hash_checks().eq(observed.hash_checks()));
    for component in 0..3 {
        assert!(plain.rows(component).eq(observed.rows(component)));
    }
}

pub(super) fn alongside(bytes: &[u8], budget: usize) -> Vec<Picture> {
    let mut plain = Decoder::default();
    let mut observed = Decoder::with_block_maps(budget);
    let mut pictures = Vec::new();
    for au in assemble(bytes) {
        let a = plain.decode(&au).unwrap().unwrap();
        let b = observed.decode(&au).unwrap().unwrap();
        assert_eq!(a.block_map(), Err(BlockMapError::Disabled));
        same_picture(&a, &b);
        pictures.push(b);
    }
    pictures
}
// VTM 24.0, 128x128 4:2:0 10-bit. POC 2 switches to two slices.
// One stream changes deblocking offsets (+3, -5), the other uses
// separate QP subdivisions (P: 2, I: 4). POC 3 returns to PPS 0 and
// references POC 2. DecoderApp hashes cover all samples in yuv420p10le.
#[test]
fn changing_pps_keeps_the_same_dpb_at_every_observation_budget() {
    check_pps_switch(
        include_bytes!("../vtm-ibc-pps-switch.vvc"),
        (185, 105),
        "988fab3216bf8612a47113154086675328d3d8c31941301fbc84d67df0a55a50",
    );
    check_pps_switch(
        include_bytes!("../vtm-ibc-pps-qp.vvc"),
        (89, 46),
        "617a21eaa2226ea59b9a84e4050d9a2267b4461fb49b5d27ae4d174778c95fd1",
    );
}
fn check_pps_switch(bytes: &[u8], changed: (usize, usize), expected: &str) {
    use super::{DecodeSupport, VvcOutputOrder};
    let aus = assemble(bytes);
    assert_eq!(aus.len(), 4);
    let mut order = VvcOutputOrder::default();
    let mut support = DecodeSupport::default();
    for (au, id) in aus.iter().zip([0, 0, 1, 0]) {
        assert_eq!(au.picture_header().prefix.ph_pic_parameter_set_id, id);
        assert_eq!(au.slices().len(), if id == 1 { 2 } else { 1 });
        support
            .advance(au, &order.observe(au, ()).unwrap())
            .unwrap();
    }

    let pictures = alongside(bytes, BUDGET);
    let mut sum = Sha256::new();
    for (pic, (cus, ibc)) in pictures
        .iter()
        .zip([(40, 23), (113, 53), changed, (93, 59)])
    {
        let map = pic.block_map().unwrap();
        check_index(map);
        assert_eq!(map.units().len(), cus);
        assert_eq!(
            map.units().iter().filter(|u| u.mode == Mode::Ibc).count(),
            ibc
        );
        for c in 0..3 {
            for &v in pic.rows(c).flatten() {
                sum.update(v.to_le_bytes());
            }
        }
    }
    assert_eq!(format!("{:x}", sum.finalize()), expected);
    for budget in [0, 1, BUDGET] {
        let mut dec = Decoder::with_block_maps(budget);
        for (i, au) in aus.iter().enumerate() {
            let replay = budget == BUDGET && i + 1 < aus.len();
            let pic = if replay {
                dec.decode_without_block_map(au)
            } else {
                dec.decode(au)
            }
            .unwrap()
            .unwrap();
            same_picture(&pictures[i], &pic);
            if replay {
                assert_eq!(pic.block_map(), Err(BlockMapError::Disabled));
            } else if budget < BUDGET {
                assert_eq!(pic.block_map(), Err(BlockMapError::BudgetExceeded));
            } else {
                assert_eq!(pic.block_map(), pictures[i].block_map());
            }
        }
    }
}

// Generated independently with VTM 24.0 DecoderApp --TraceFile=blocks.stats
// --TraceRule=D_BLOCK_STATISTICS_ALL:poc>=0. Hash x and y as little-endian
// u16 and all remaining fields except motion as single bytes, in
// the order below for every non-empty luma PredMode record in decode order.
// VTM emits zero-area luma records for separate chroma leaves.
// VTM omits MergeFlag on skip; §7.4.12.5 infers it as one. For each
// inter list append RefIdx, reference POC from the decoder log, then
// the two signed little-endian i32 MotionBuf components, or 0xff alone
// for an unused list.
fn compare_stats(pictures: &[Picture], expected: &str) {
    for pic in pictures {
        assert_eq!(
            pic.hash_checks().collect::<Vec<_>>(),
            [HashCheck::Compared {
                method: HashMethod::Md5,
                y: true,
                chroma: Some([true, true])
            }]
        );
    }
    assert_eq!(trace_digest(pictures, false), expected);
}

pub(super) fn check_index(map: &BlockMap) {
    let mut area = 0;
    for cu in map.units() {
        let r = cu.rect;
        assert_eq!(
            cu.ctu_address,
            (r.y / map.ctu_size) * map.coded_width.div_ceil(map.ctu_size) + r.x / map.ctu_size
        );
        area += r.width * r.height;
        for y in r.y..r.y + r.height {
            for x in r.x..r.x + r.width {
                assert!(std::ptr::eq(map.at(x, y).unwrap(), cu));
            }
        }
    }
    assert_eq!(area, map.coded_width * map.coded_height);
    assert!(map.at(map.coded_width, 0).is_none());
    assert!(map.at(0, map.coded_height).is_none());
}

// For partitioned pictures include IndependentSliceIdx, the raster CTU
// address and SliceQpY immediately after POC. Subblock (0xfe) and
// geometric (0xfd) prediction have no single pair of reference slots.
pub(super) fn trace_digest(pictures: &[Picture], partitioned: bool) -> String {
    let mut hash = Sha256::new();
    for pic in pictures {
        let map = pic.block_map().unwrap();
        assert!(map.retained_bytes() <= BUDGET);
        check_index(map);
        for cu in map.units() {
            let r = cu.rect;
            if !partitioned {
                assert_eq!(cu.slice_index, 0);
            }
            hash.update([pic.poc() as u8]);
            if partitioned {
                hash.update([
                    cu.slice_index as u8,
                    cu.ctu_address as u8,
                    cu.slice_qp_y as u8,
                ]);
            }
            hash.update(u16::try_from(r.x).unwrap().to_le_bytes());
            hash.update(u16::try_from(r.y).unwrap().to_le_bytes());
            hash.update([
                r.width as u8,
                r.height as u8,
                match cu.mode {
                    Mode::Inter => 0,
                    Mode::Intra => 1,
                    Mode::Ibc => 2,
                    Mode::Palette => 3,
                },
                cu.qp_y as u8,
                cu.qt_depth,
                cu.mtt_depth,
                u8::from(cu.skip),
                u8::from(cu.merge),
                cu.intra_mode.unwrap_or(u8::MAX),
            ]);
            if cu.mode == Mode::Inter {
                if partitioned {
                    match cu.motion {
                        InterMotion::Subblock => {
                            hash.update([0xfe]);
                            continue;
                        }
                        InterMotion::Geometric => {
                            hash.update([0xfd]);
                            continue;
                        }
                        _ => {}
                    }
                }
                let InterMotion::Translational(lists) = cu.motion else {
                    panic!("unexpected type of inter prediction");
                };
                for slot in lists {
                    let Some(mv) = slot else {
                        hash.update([u8::MAX]);
                        continue;
                    };
                    let VvcReferenceSource::Picture { poc, .. } = mv.reference else {
                        panic!("these sequences require coded references");
                    };
                    hash.update([mv.ref_idx, poc as u8]);
                    hash.update(mv.dx_16.to_le_bytes());
                    hash.update(mv.dy_16.to_le_bytes());
                }
            }
        }
    }
    format!("{:x}", hash.finalize())
}

fn coded(ref_idx: u8, poc: i32, dx_16: i32, dy_16: i32) -> Translation {
    Translation {
        ref_idx,
        reference: VvcReferenceSource::Picture { id: (), poc },
        dx_16,
        dy_16,
    }
}

#[test]
fn skip_luma_replays_actual_table_27_taps_and_rejects_unproved_cus() {
    // VTM 24.0 D_BLOCK_STATISTICS_ALL: the 4x16 CU at (12,104)
    // is a regular skip. MotionBufL0 = (-9,75) in sixteenths. Using
    // the displayed rounded MVL0 = (-2,19) in quarters is incorrect.
    let data = include_bytes!("../vtm-affine-prof.vvc");
    let pictures = alongside(data, BUDGET);
    let map = pictures[1].block_map().unwrap();
    let op = map.uni_at(UniPlane::Luma, 12, 104).unwrap();
    assert_eq!((op.slice_index, op.list), (0, 0));
    assert_eq!(op.motion, coded(0, 0, -9, 75));
    let rows = pictures[0].rows(0).collect::<Vec<_>>();
    let output = pictures[1].rows(0).collect::<Vec<_>>();
    let mut first = Vec::new();
    for y in 104..120 {
        for x in 12..16 {
            let sample = map
                .uni_at(UniPlane::Luma, x, y)
                .unwrap()
                .predict(|tap| {
                    let (u, v) = tap.at;
                    let value = rows[v as usize][u as usize];
                    if (x, y) == (12, 104) {
                        first.push((tap, value));
                    }
                    Some(value)
                })
                .unwrap();
            assert_eq!(sample.filter.phase, [7, 11]);
            assert_eq!(sample.filter.fractional_bits, 4);
            assert_eq!(sample.value, output[y as usize][x as usize]);
            if (x, y) == (12, 104) {
                assert_eq!((sample.filter.interpolated(), sample.value), (4152, 260));
            }
        }
    }
    assert_eq!(first.len(), 64);
    assert_eq!(first[0].0.at, (8, 105));
    assert_eq!(first[63].0.at, (15, 112));
    assert_eq!(first[3].0.weights, [45, -1]);
    assert_eq!(
        first[..8].iter().map(|(_, v)| *v).collect::<Vec<_>>(),
        [738, 596, 459, 366, 334, 372, 463, 579]
    );
    assert!(op.predict(|_| None).is_none());
    assert!(op.predict(|_| Some(1024)).is_none());
    assert!(map.uni_at(UniPlane::Luma, 8, 0).is_none()); // affine
    assert!(map.uni_at(UniPlane::Luma, 0, 0).is_none()); // no uncoded translation
    assert!(map.uni_at(UniPlane::Luma, 128, 0).is_none());
    assert!(
        pictures[0]
            .block_map()
            .unwrap()
            .uni_at(UniPlane::Luma, 12, 104)
            .is_none()
    );
}

#[test]
fn skip_trace_checks_the_selected_luma_weight_and_every_vtm_sample() {
    // Re-encode DecoderApp's 128x128 10-bit vtm-affine-prof output with
    // VTM 24.0 lowdelay_P, QP 28, DPH MD5. Enable RPR, LMCS and both
    // weighted prediction flags. Disable affine, PROF, SbTMVP, SAO,
    // DBF, ALF, dual tree, MTS, SBT and temporal filtering.
    let data = include_bytes!("../vtm-skip-default.vvc");
    let units = assemble(data);
    let p = &units[1];
    let config = p.config();
    assert!(config.sequence().prefix.sps_ref_pic_resampling_enabled_flag);
    assert!(config.sequence().sps_lmcs_enabled_flag);
    assert!(p.picture_header().ph_lmcs_aps_id.is_none());
    assert!(config.picture().pps_weighted_pred_flag);
    assert!(config.picture().pps_weighted_bipred_flag);
    let weights = p.slices()[0].controls.weights.as_ref().unwrap();
    assert_eq!(weights.delta_luma_weight_l0, [None]);
    let pictures = alongside(data, BUDGET);
    let map = pictures[1].block_map().unwrap();
    // VTM D_BLOCK_STATISTICS_ALL. Two half-sample phases in the first
    // CU and the alternative half-pel filter (IMVMode=3) in the second.
    let regular = map.uni_at(UniPlane::Luma, 32, 8).unwrap();
    assert_eq!(regular.motion, coded(0, 0, -56, -24));
    assert_eq!(regular.hpel_if_idx, Some(0));
    let alternative = map.uni_at(UniPlane::Luma, 92, 16).unwrap();
    assert_eq!(alternative.motion, coded(0, 0, 0, -56));
    assert_eq!(alternative.hpel_if_idx, Some(1));
    let reference: Vec<_> = pictures[0].rows(0).collect();
    let output: Vec<_> = pictures[1].rows(0).collect();
    let mut counts = [0; 5];
    for cu in map.units().iter().filter(|cu| cu.skip) {
        let r = cu.rect;
        let op = map.uni_at(UniPlane::Luma, r.x, r.y).unwrap();
        counts[0] += 1;
        counts[1] += i32::from((op.motion.dx_16 | op.motion.dy_16) & 15 != 0);
        for y in r.y..r.y + r.height {
            for x in r.x..r.x + r.width {
                let predicted = map
                    .uni_at(UniPlane::Luma, x, y)
                    .unwrap()
                    .predict(|tap| {
                        counts[3] += 1;
                        let (u, v) = tap.at;
                        counts[4] += i32::from((u as i32, v as i32) != tap.requested);
                        Some(reference[v as usize][u as usize])
                    })
                    .unwrap();
                counts[2] += 1;
                assert_eq!(predicted.value, output[y as usize][x as usize], "{x},{y}");
            }
        }
    }
    // CUs, fractional CUs, luma samples, filter reads, edge extensions.
    assert_eq!(counts, [92, 89, 7040, 355584, 1896]);
    assert!(
        pictures
            .iter()
            .all(|p| p.hash_checks().eq([HashCheck::Compared {
                method: HashMethod::Md5,
                y: true,
                chroma: Some([true, true]),
            }]))
    );
    let mut cold = Decoder::with_block_maps(BUDGET);
    cold.decode_without_block_map(&units[0]).unwrap();
    let replay = cold.decode(p).unwrap().unwrap();
    assert_eq!(replay.block_map().unwrap(), map);
}

// VTM 24.0 lowdelay_P as above, WeightedPredP=0. Replace Cb/Cr by
// distinct moving gradients. FFmpeg with -apply_cropping 0 matches
// the uncropped controls and the visible planes match DecoderApp.
#[test]
fn skip_420_reads_match_both_vtm_planes_inside_the_coded_crop() {
    check_chroma_crop(
        include_bytes!("../vtm-skip-420-crop.vvc"),
        10,
        (2, 2),
        (10, 6),
        92,
        [91, 1637, 24128],
        [
            "29ab3851639cc6a5b5d7a1c8d2c6580c54b3a9d1de40277f2a4e11087b602d9e",
            "c8f053855cfed847f4fb3e3d2f3879555e16e6dda73696994628141bc51ecd46",
        ],
    );
}

#[test]
fn skip_422_scales_vertical_motion_only_in_the_full_height_plane() {
    check_chroma_crop(
        include_bytes!("../vtm-skip-422-crop.vvc"),
        8,
        (2, 1),
        (10, 5),
        77,
        [261, 2859, 36048],
        [
            "825df4642ce6681d78ebec4ef92033e211d36710b881e4b227a759e7ecf0a8f0",
            "52100e9248a9a6320ed80b3f05380a4a65721a218506541ce2d4ea309144eaca",
        ],
    );
}

#[test]
fn skip_444_scales_both_motion_axes_in_the_full_size_plane() {
    check_chroma_crop(
        include_bytes!("../vtm-skip-444-crop.vvc"),
        12,
        (1, 1),
        (9, 5),
        79,
        [254, 6322, 57664],
        [
            "cd1e8cf1e68c8a15ccb32c65d977c4d90652819a3ed1d89967936a973a5c7dd6",
            "7abb938dc8b0e4bb91196169a8db086408d112c59021500de9caf5ee0a1c529a",
        ],
    );
}

fn check_chroma_crop(
    data: &[u8],
    depth: u8,
    (sw, sh): (u32, u32),
    (x, y): (u32, u32),
    skip_count: usize,
    expected_counts: [usize; 3],
    digests: [&str; 2],
) {
    let pictures = alongside(data, BUDGET);
    let map = pictures[1].block_map().unwrap();
    assert_eq!(pictures[1].bit_depth(), depth);
    assert_eq!(
        map.crop,
        Rect {
            x,
            y,
            width: 112,
            height: 120
        }
    );
    assert_eq!(map.units().iter().filter(|u| u.skip).count(), skip_count);
    assert!(map.uni_at(UniPlane::Cb, 128 / sw, 4).is_none());
    assert!(map.uni_at(UniPlane::Cr, 4, 128 / sh).is_none());
    assert!(map.uni_at(UniPlane::Cb, u32::MAX, 4).is_none());
    assert!(
        pictures
            .iter()
            .all(|p| p.hash_checks().eq([HashCheck::Compared {
                method: HashMethod::Md5,
                y: true,
                chroma: Some([true, true]),
            }]))
    );

    for (component, expected) in (1..=2).zip(digests) {
        check_uni_samples(
            &pictures,
            UniMode::Skip,
            component,
            (sw, sh),
            expected_counts,
            expected,
            |_| None,
        );
    }
}

#[test]
fn uncoded_predictions_match_every_weighted_vtm_component_and_tap() {
    // VTM 24.0, QP 28, WeightedPredMethod=1. Fade the
    // vtm-affine-prof luma and two distinct moving chroma gradients.
    // 4:2:0 uses a B GOP in decoding order 0, 2, 1. POC 1 selects
    // L1[0] = POC 2. The two lowdelay P controls select L0[0] = POC 0.
    // 4:2:2 has one 64-pixel column per slice. Change the second SH's
    // luma (delta, offset) to (-15, -31), chroma (deltas, delta offsets)
    // to ([-7, 13], [-30, 31]) and refresh DPH from DecoderApp.
    // The independent oracle uses D_HEADER, D_BLOCK_STATISTICS_ALL
    // (MotionBufLX and IMVMode), VTM filter tables and (982)–(993).
    // Separate digests use SkipFlag=1 and SkipFlag=MergeFlag=RootCbf=0.
    // VTM and FFmpeg reproduce identical complete output planes.
    for (data, depth, chroma, skips, expected) in [
        (
            include_bytes!("../vtm-skip-420-wp.vvc").as_slice(),
            10,
            (2, 2),
            48,
            [
                (
                    (56, 108),
                    [0, 3840, 113824],
                    "a4490da39dd34568b8ee39250562f459ce3d101f078588717a475794ced156a3",
                    [0, 192, 4224],
                    "6f10b8a777e5272390ba9398c6037c61017955f3cb6a65a9e7966fa256cb654d",
                ),
                (
                    (71, 28),
                    [0, 960, 12240],
                    "b2c4c6eac2fef659afab765b0b8ccfe6623c98b32ac24d7ddc7517692ad2e9c5",
                    [0, 48, 768],
                    "951c71c871833b17a23b15db83058cb27ce38aba430da249833dc1b240d73601",
                ),
                (
                    (56, -20),
                    [0, 960, 12240],
                    "04c69ad707012bd9680a1b5f844e0fa9600f0a2d17c7b1289926648c57786d0c",
                    [0, 48, 768],
                    "5a6e6b5e8595d35adeb211024597cf3e5edaa1b6df494af6d322bab3b4006790",
                ),
            ],
        ),
        (
            include_bytes!("../vtm-skip-422-wp.vvc").as_slice(),
            8,
            (2, 1),
            70,
            [
                (
                    (56, 27),
                    [0, 6816, 170112],
                    "10503b5fd2540d687e322798100f10019f57b16b52c0ef94a04acf0695a92f2e",
                    [0, 2240, 88256],
                    "7e04216eeacdc5885ffc1c83ec519bf12250d86baa600571bdc82c2304a9e1bd",
                ),
                (
                    (71, 6),
                    [0, 3408, 29952],
                    "6aa19ce1af97d07f3ce48d340c4cee2c44625a41eb6d985eeed9a63bb1591955",
                    [0, 1120, 13504],
                    "46a1078596981361806d35959e5388f47bb325a6abe404974efc8e90873fe85d",
                ),
                (
                    (56, -5),
                    [0, 3408, 29952],
                    "3d6c1c8ebbeb1106c80ce94043231529046f8d6203719331c67c9f3825ac78c4",
                    [0, 1120, 13504],
                    "3542a1168d24aaaebdac05736b87272e817eeb40e42d0c8f9b5b554f66dd0c20",
                ),
            ],
        ),
        (
            include_bytes!("../vtm-skip-444-wp.vvc").as_slice(),
            12,
            (1, 1),
            35,
            [
                (
                    (56, 432),
                    [0, 3264, 152224],
                    "39e9421c3364b347845448cccb5e178715fbbe9fe539567d15b71f743e2f58be",
                    [0, 704, 28928],
                    "c68b7ac13b21d3f48d22f067542a8b6654d7e913ff7d0ac9a54c0f661720192b",
                ),
                (
                    (71, 96),
                    [0, 3264, 39840],
                    "e4f9adc528c30429baada28d2aac5c8fb28ac093911f04e3c68ac22ce5f72bd5",
                    [0, 704, 7424],
                    "348295a794bc3ade0981893adc7763393173e55aae166d483ba4899b9da1f3e3",
                ),
                (
                    (56, -80),
                    [0, 3264, 39840],
                    "91f8016027022450848eb6574bbc5587eba9400236b1b1bd8263240a61d83ef1",
                    [0, 704, 7424],
                    "39d3b1ddf7aa33f75c96f09eb750d284b7bea115319fa02f4a34b9cd8e4b6f7d",
                ),
            ],
        ),
    ] {
        let pictures = alongside(data, BUDGET);
        let pair = &pictures[pictures.len() - 2..];
        let map = pair[1].block_map().unwrap();
        assert_eq!(pair[1].bit_depth(), depth);
        let list = usize::from(chroma == (2, 2));
        let second_slice = |x| chroma == (2, 1) && x >= 64;
        for unit in map.units().iter().filter(|u| u.skip) {
            let op = map
                .uni_at(UniPlane::Luma, unit.rect.x, unit.rect.y)
                .unwrap();
            assert_eq!(op.mode, UniMode::Skip);
            assert_eq!(op.slice_index, usize::from(second_slice(unit.rect.x)));
            assert_eq!(op.list, list);
            assert_eq!(op.motion.ref_idx, 0);
            assert_eq!(
                op.motion.reference.poc(),
                Some(if list == 1 { 2 } else { 0 })
            );
        }
        assert_eq!(map.units().iter().filter(|u| u.skip).count(), skips);
        assert!(
            pictures
                .iter()
                .all(|p| p.hash_checks().eq([HashCheck::Compared {
                    method: HashMethod::Md5,
                    y: true,
                    chroma: Some([true, true])
                }]))
        );
        for (component, ((weight, offset), counts, digest, other_counts, other_digest)) in
            expected.into_iter().enumerate()
        {
            for (mode, counts, digest) in [
                (UniMode::Skip, counts, digest),
                (UniMode::Amvp, other_counts, other_digest),
            ] {
                check_uni_samples(
                    pair,
                    mode,
                    component,
                    if component == 0 { (1, 1) } else { chroma },
                    counts,
                    digest,
                    |x| {
                        let (weight, offset) = if second_slice(x) {
                            [(49, -31), (57, -16), (77, 5)][component]
                        } else {
                            (weight, offset)
                        };
                        Some(UniWeight {
                            signalled: true,
                            log2_denom: 6,
                            weight,
                            offset,
                        })
                    },
                );
            }
        }
        let units = assemble(data);
        let mut cold = Decoder::with_block_maps(BUDGET);
        let (last, sources) = units.split_last().unwrap();
        for source in sources {
            cold.decode_without_block_map(source).unwrap();
        }
        let replay = cold.decode(last).unwrap().unwrap();
        assert_eq!(replay.block_map().unwrap(), map);
    }
}

fn check_uni_samples(
    pictures: &[Picture],
    mode: UniMode,
    component: usize,
    (sw, sh): (u32, u32),
    expected_counts: [usize; 3],
    expected: &str,
    weight: impl Fn(u32) -> Option<UniWeight>,
) {
    let map = pictures[1].block_map().unwrap();
    let plane = [UniPlane::Luma, UniPlane::Cb, UniPlane::Cr][component];
    let (left, top) = (map.crop.x / sw, map.crop.y / sh);
    // Independent raster digests from VTM D_BLOCK_STATISTICS_ALL
    // MotionBufLX, interpolation filters and raw DPB samples. Hash
    // little-endian coordinates, motion, phases, pre/post-rounding
    // predictions and every loaded tap, including its two coefficients.
    let reference: Vec<_> = pictures[0].rows(component).collect();
    let output: Vec<_> = pictures[1].rows(component).collect();
    let mut digest = Sha256::new();
    let mut counts = [0; 3];
    let mut taps = Vec::with_capacity(64);
    for y in top..top + map.crop.height / sh {
        for x in left..left + map.crop.width / sw {
            let Some(op) = map.uni_at(plane, x, y).filter(|op| op.mode == mode) else {
                continue;
            };
            assert_eq!(op.hpel_if_idx.is_some(), component == 0);
            assert_eq!(op.weight(), weight(x * sw));
            taps.clear();
            let prediction = op.predict(|tap| {
                let (u, v) = tap.at;
                let value = *reference
                    .get(v.checked_sub(top)? as usize)?
                    .get(u.checked_sub(left)? as usize)?;
                taps.push((tap, value));
                Some(value)
            });
            let Some(p) = prediction else {
                counts[0] += 1;
                continue;
            };
            let scale = if component == 0 { 1 } else { 2 };
            assert_eq!(p.filter.denominator, 16 * scale as u8);
            assert_eq!(
                p.filter.delta,
                [
                    op.motion.dx_16 * scale / sw as i32,
                    op.motion.dy_16 * scale / sh as i32
                ]
            );
            assert_eq!(p.value, output[(y - top) as usize][(x - left) as usize]);
            counts[1] += 1;
            counts[2] += taps.len();
            digest.update(x.to_le_bytes());
            digest.update(y.to_le_bytes());
            digest.update(p.filter.delta[0].to_le_bytes());
            digest.update(p.filter.delta[1].to_le_bytes());
            digest.update(p.filter.phase);
            digest.update(p.filter.interpolated().to_le_bytes());
            digest.update(p.value.to_le_bytes());
            for (tap, value) in &taps {
                digest.update(tap.at.0.to_le_bytes());
                digest.update(tap.at.1.to_le_bytes());
                digest.update(tap.weights[0].to_le_bytes());
                digest.update(tap.weights[1].to_le_bytes());
                digest.update(value.to_le_bytes());
            }
        }
    }
    assert_eq!(counts, expected_counts);
    assert_eq!(format!("{:x}", digest.finalize()), expected);
}

#[test]
fn two_lists_are_combined_before_rounding_on_every_plane() {
    // VTM 24.0, 128x128 10-bit 4:2:0 moving sinusoids, QP 28, GOP 2
    // in decode order 0,2,1. No filters, BDOF, DMVR, BCW or WP. The
    // independent digests use MotionBufL0/1 and VTM's filter tables with
    // DecoderApp reference pixels (also identical to FFmpeg 9.1).
    let frames = alongside(include_bytes!("../vtm-bi-skip.vvc"), BUDGET);
    assert_eq!(
        frames.iter().map(Picture::poc).collect::<Vec<_>>(),
        [0, 2, 1]
    );
    let map = frames[2].block_map().unwrap();
    assert!(map.uni_at(UniPlane::Luma, 11, 7).is_none());
    for (component, (plane, expected)) in [
        (
            UniPlane::Luma,
            "82fb3f8d2a2d97179df0eb33ea63b3e4bda4025f58eadbeb844afb3b52ba07a7",
        ),
        (
            UniPlane::Cb,
            "c01d0964673323d5fbb1d1c4681bb0331b020e6c8279bde6d3d20de6c7091eeb",
        ),
        (
            UniPlane::Cr,
            "7da0752d12db36bc451581dd9ccb5a34dd5b97dfb4f867297927a915514fda15",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let mut digest = Sha256::new();
        let refs = [0, 1].map(|i| frames[i].rows(component).collect::<Vec<_>>());
        let mut taps = Vec::with_capacity(64);
        for (y, row) in frames[2].rows(component).enumerate() {
            let y = y as u32;
            for (x, &sample) in row.iter().enumerate() {
                let x = x as u32;
                digest.update(x.to_le_bytes());
                digest.update(y.to_le_bytes());
                digest.update(sample.to_le_bytes());
                let [Some(l0), Some(l1)] = map.prediction_at(plane, x, y).unwrap() else {
                    panic!()
                };
                assert_eq!((l0.list, l1.list), (0, 1));
                let [a, b] = [l0, l1].map(|op| {
                    assert_eq!(op.mode, UniMode::Skip);
                    assert_eq!(op.motion.reference.poc(), Some(frames[op.list].poc()));
                    taps.clear();
                    let filter = op
                        .interpolate(|tap| {
                            let value = refs[op.list][tap.at.1 as usize][tap.at.0 as usize];
                            taps.push((tap, value));
                            Some(value)
                        })
                        .unwrap();
                    assert_eq!(taps.len(), if component == 0 { 64 } else { 16 });
                    digest.update(filter.delta[0].to_le_bytes());
                    digest.update(filter.delta[1].to_le_bytes());
                    digest.update(filter.phase);
                    digest.update(filter.interpolated().to_le_bytes());
                    for (tap, value) in &taps {
                        digest.update(tap.at.0.to_le_bytes());
                        digest.update(tap.at.1.to_le_bytes());
                        digest.update(tap.weights[0].to_le_bytes());
                        digest.update(tap.weights[1].to_le_bytes());
                        digest.update(value.to_le_bytes());
                    }
                    filter
                });
                assert_eq!(a.average(b), Some(sample));
                if (component, x, y) == (0, 11, 7) {
                    assert!(l0.predict(|_| panic!()).is_none());
                    assert!(a.average(a).is_none());
                    assert!(b.average(a).is_none());
                    // Averaging two already rounded samples would give 456.
                    assert_eq!(
                        (a.interpolated(), b.interpolated(), sample),
                        (5963, 8601, 455)
                    );
                }
            }
        }
        assert_eq!(format!("{:x}", digest.finalize()), expected);
    }
}

#[test]
fn bidirectional_prediction_refuses_actual_refinement_but_allows_same_side_references() {
    // As above with BDOF/DMVR enabled. At (0,0) the MMVD skip runs
    // BDOF: the unrefined average is 489 instead of 485.
    let frames = alongside(include_bytes!("../vtm-bi-bdof.vvc"), BUDGET);
    let map = frames[2].block_map().unwrap();
    assert_eq!(frames[2].rows(0).next().unwrap()[0], 485);
    assert!(map.at(0, 0).unwrap().skip);
    for plane in [UniPlane::Luma, UniPlane::Cb, UniPlane::Cr] {
        assert!(map.prediction_at(plane, 0, 0).is_none());
    }
    // DMVR only. The MMVD skip above the boundary is not refined,
    // while the next skip uses DMVR (472 before refinement, 471 after).
    let frames = alongside(include_bytes!("../vtm-bi-dmvr.vvc"), BUDGET);
    let map = frames[2].block_map().unwrap();
    assert_eq!(frames[2].rows(0).nth(16).unwrap()[4], 471);
    assert!(map.prediction_at(UniPlane::Luma, 4, 15).is_some());
    assert!(map.prediction_at(UniPlane::Luma, 4, 16).is_none());
    assert!(map.prediction_at(UniPlane::Cb, 2, 8).is_none());
    // Low-delay VTM GOP 4. Both tools remain enabled in the sequence.
    // POC 1 and 3 use two slots resolving to the same picture.
    let frames = alongside(include_bytes!("../vtm-bi-references.vvc"), BUDGET);
    for (frame, expected) in frames[1..].iter().zip([[0, 0], [1, 0], [2, 2]]) {
        let map = frame.block_map().unwrap();
        let lists = map.prediction_at(UniPlane::Luma, 0, 0).unwrap();
        assert_eq!(
            lists.map(|leg| leg.unwrap().motion.reference.poc().unwrap()),
            expected
        );
    }
}

#[test]
fn deblocking_excludes_actual_edge_writes_and_coincident_values_on_each_plane() {
    // VTM 24.0 lowdelay_P, CTU64, QP 28, beta/tC offsets +6. Two
    // constant pictures with a step in the second one's right (4:2:0,
    // 4:4:4) or top (4:2:2) half. The other half has zero-motion Skip.
    // Raw DecoderApp and FFmpeg 9.1 agree on both pictures. Digest the
    // LE coded coordinates and source value for each safe visible sample
    // in Y/Cb/Cr raster order, independently derived from the VTM blocks.
    for (data, chroma_units, expected, writes, safe_digest, raw_digest) in [
        (
            include_bytes!("../vtm-trace-dbf-420-crop.vvc").as_slice(),
            (2, 2),
            [4700, 1248, 1248],
            [840, 180, 180],
            "3ed7d8c64557c0b5a2b3e7ec820542b6a6356c11c1ff11374db22690e15689ff",
            "367486d26d02e74639a27a50b053e16a4bfa15ee1ff07a4d3f314adf74f263ed",
        ),
        (
            include_bytes!("../vtm-trace-dbf-422-row.vvc"),
            (2, 1),
            [5000, 3016, 3016],
            [768, 192, 192],
            "0087abb293567c7cba543ad239ea21a49e420245ab776bb36b42198a2f775058",
            "e6033d632b02583fa27f23c3de085dc408c20bc4f2647b44d3303ce759a10806",
        ),
        (
            include_bytes!("../vtm-trace-dbf-444.vvc"),
            (1, 1),
            [5000, 6728, 6728],
            [896, 384, 384],
            "3d9181692d5168eecbf5c3e478831e4c232fdfdaeb9db5b6f5ced7f7ee4f7064",
            "ab3a91224325501d0f6672d36250e5b5bdc242ff125769623c653ede033e0dee",
        ),
    ] {
        let frames = alongside(data, BUDGET);
        let map = frames[1].block_map().unwrap();
        assert_eq!(native_sha256(&frames[1]), raw_digest);
        let mut digest = Sha256::new();
        let mut count = [0; 3];
        let mut changed = [0; 3];
        for (c, plane) in [UniPlane::Luma, UniPlane::Cb, UniPlane::Cr]
            .into_iter()
            .enumerate()
        {
            let (sw, sh) = if c == 0 { (1, 1) } else { chroma_units };
            let (left, top) = (map.crop.x / sw, map.crop.y / sh);
            for (j, (src, dst)) in frames[0].rows(c).zip(frames[1].rows(c)).enumerate() {
                let y = top + j as u32;
                for (i, (&before, &after)) in src.iter().zip(dst).enumerate() {
                    let x = left + i as u32;
                    if map.at(x * sw, y * sh).unwrap().skip && before != after {
                        changed[c] += 1;
                    }
                    let Some(op) = map.uni_at(plane, x, y) else {
                        continue;
                    };
                    assert_eq!(op.mode, UniMode::Skip);
                    let value = op
                        .predict(|tap| {
                            assert_eq!(tap.at, (x, y));
                            Some(before)
                        })
                        .unwrap()
                        .value;
                    assert_eq!(value, after);
                    count[c] += 1;
                    digest.update(x.to_le_bytes());
                    digest.update(y.to_le_bytes());
                    digest.update(before.to_le_bytes());
                }
            }
        }
        assert_eq!(count, expected);
        assert_eq!(changed, writes);
        assert_eq!(format!("{:x}", digest.finalize()), safe_digest);
    }
}

#[test]
fn deblocking_guards_implicit_transform_edges_without_coded_coefficients() {
    // VTM MaxTbSizeY=32, WPP. The skipped 64x64 CU has internal
    // boundaries on both axes despite having no coded residuals.
    let frames = alongside(include_bytes!("../vtm-wpp-slices-tb32.vvc"), BUDGET);
    let map = frames[1].block_map().unwrap();
    let cu = map.at(0, 0).unwrap();
    assert!(cu.skip);
    assert_eq!((cu.rect.width, cu.rect.height), (64, 64));
    for (plane, lo, hi) in [
        (UniPlane::Luma, 24, 39),
        (UniPlane::Cb, 12, 19),
        (UniPlane::Cr, 12, 19),
    ] {
        for (d, allowed) in [(lo, true), (lo + 1, false), (hi - 1, false), (hi, true)] {
            for (x, y) in [(d, lo), (lo, d)] {
                assert_eq!(map.uni_at(plane, x, y).is_some(), allowed);
            }
        }
    }
}

#[test]
fn skip_monochrome_has_no_placeholder_chroma_prediction() {
    // VTM 24.0 lowdelay_P, two identical 64x64 10-bit pictures.
    let pictures = alongside(include_bytes!("../vtm-skip-gray.vvc"), BUDGET);
    let map = pictures[1].block_map().unwrap();
    assert!(map.uni_at(UniPlane::Luma, 0, 0).is_some());
    assert!(map.uni_at(UniPlane::Cb, 0, 0).is_none());
}

#[test]
fn skip_chroma_only_weights_leave_unweighted_luma_available() {
    // VTM 24.0 WeightedPredMethod=1, two 64x64 frames (100,103,177)
    // then (100,119,155), scaled for 8/10/12 bits. A single Skip has
    // offsets for both chromas. The 10-bit control reconstructs Cb=413.
    for (data, position, first_cb, output) in [
        (
            include_bytes!("../vtm-skip-420-weight.vvc").as_slice(),
            (31, 31),
            413,
            [400, 477, 620],
        ),
        (
            include_bytes!("../vtm-skip-422-weight.vvc").as_slice(),
            (31, 63),
            103,
            [100, 119, 155],
        ),
        (
            include_bytes!("../vtm-skip-444-weight.vvc").as_slice(),
            (63, 63),
            1648,
            [1600, 1904, 2480],
        ),
    ] {
        let units = assemble(data);
        let weights = units[1].slices()[0].controls.weights.as_ref().unwrap();
        assert_eq!(weights.delta_luma_weight_l0, [None]);
        assert_eq!(weights.delta_chroma_offset_l0, [Some([16, -22])]);
        let pictures = alongside(data, BUDGET);
        let map = pictures[1].block_map().unwrap();
        assert_eq!(map.units().len(), 1);
        let y = map.uni_at(UniPlane::Luma, 63, 63).unwrap();
        assert_eq!(y.motion, coded(0, 0, 0, 0));
        assert_eq!(y.weight(), None);
        for (plane, c, offset) in [(UniPlane::Cb, 1, 16), (UniPlane::Cr, 2, -22)] {
            let skip = map.uni_at(plane, position.0, position.1).unwrap();
            assert_eq!(
                skip.weight(),
                Some(UniWeight {
                    signalled: true,
                    log2_denom: 6,
                    weight: 64,
                    offset: offset << (skip.bit_depth - 8),
                })
            );
            let prediction = skip
                .predict(|tap| {
                    assert_eq!(tap.at, position);
                    Some(pictures[0].rows(c).nth(position.1 as usize).unwrap()[position.0 as usize])
                })
                .unwrap();
            assert_eq!(prediction.value, output[c]);
        }
        // One CU, one selected slot. Losing even one byte drops only the map.
        let bounded = alongside(data, map.retained_bytes() - 1);
        assert_eq!(bounded[1].block_map(), Err(BlockMapError::BudgetExceeded));
        same_picture(&pictures[1], &bounded[1]);
        assert_eq!(pictures[0].rows(1).next().unwrap()[0], first_cb);
        assert_eq!(
            [0, 1, 2].map(|c| pictures[1].rows(c).next().unwrap()[0]),
            output
        );
    }

    // Luma-only signalling instead dispatches both chroma planes to
    // high precision WP with a different reference window, even when
    // their final samples equal the zero-motion inputs.
    let data = include_bytes!("../vtm-skip-y-weight.vvc");
    let units = assemble(data);
    let weights = units[1].slices()[0].controls.weights.as_ref().unwrap();
    assert_eq!(weights.luma_offset_l0, [Some(16)]);
    assert_eq!(weights.delta_chroma_weight_l0, [None]);
    let pictures = alongside(data, BUDGET);
    let map = pictures[1].block_map().unwrap();
    assert!(map.at(63, 63).unwrap().skip);
    for (c, plane) in [UniPlane::Luma, UniPlane::Cb, UniPlane::Cr]
        .into_iter()
        .enumerate()
    {
        let skip = map.uni_at(plane, 31, 31).unwrap();
        assert_eq!(
            skip.weight(),
            Some(UniWeight {
                signalled: c == 0,
                log2_denom: 6,
                weight: 64,
                offset: if c == 0 { 64 } else { 0 },
            })
        );
        let prediction = skip
            .predict(|tap| {
                assert_eq!(tap.at, (31, 31));
                Some(pictures[0].rows(c).nth(31).unwrap()[31])
            })
            .unwrap();
        assert_eq!(prediction.value, pictures[1].rows(c).nth(31).unwrap()[31]);
    }
    assert!(pictures[0].rows(1).eq(pictures[1].rows(1)));
}

#[test]
fn skip_zero_weight_still_reads_every_fractional_input() {
    // VTM 24.0 WeightedPredMethod=1. Replace the second 10-bit frame's
    // moving chroma with two flat planes. Both weights drop to zero.
    let pictures = alongside(include_bytes!("../vtm-skip-zero-wp.vvc"), BUDGET);
    let map = pictures[1].block_map().unwrap();
    assert_eq!(map.uni_at(UniPlane::Luma, 8, 8).unwrap().weight(), None);
    // The same source also has 12 non-merge CUs with RootCbf=0.
    for (component, (counts, digest)) in [
        (
            [0, 1152, 47296],
            "afd6e3721e7fcd1f7b6d568103a7338df6f397399dbce9bb75e627c03d2ac707",
        ),
        (
            [0, 288, 3648],
            "f39bd43795898a6999125486b4090a4566433de9b489ec5c2a11d37d040ec0b8",
        ),
        (
            [0, 288, 3648],
            "2a993831c87ca9d9a86cd3a62bced6b461732611d7053694db4b03f76e831d5b",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        check_uni_samples(
            &pictures,
            UniMode::Amvp,
            component,
            if component == 0 { (1, 1) } else { (2, 2) },
            counts,
            digest,
            |_| {
                (component != 0).then_some(UniWeight {
                    signalled: true,
                    log2_denom: 6,
                    weight: 0,
                    offset: 400,
                })
            },
        );
    }
    for (c, plane, internal) in [(1, UniPlane::Cb, 6543), (2, UniPlane::Cr, 9432)] {
        let skip = map.uni_at(plane, 4, 4).unwrap();
        assert_eq!(
            skip.weight(),
            Some(UniWeight {
                signalled: true,
                log2_denom: 6,
                weight: 0,
                offset: 400
            })
        );
        let mut reads = 0;
        let value = skip
            .predict(|tap| {
                reads += 1;
                Some(pictures[0].rows(c).nth(tap.at.1 as usize).unwrap()[tap.at.0 as usize])
            })
            .unwrap();
        assert_eq!(reads, 16);
        assert_eq!(value.filter.interpolated(), internal);
        assert_eq!(value.value, 400);
        assert_eq!(value.value, pictures[1].rows(c).nth(4).unwrap()[4]);
        assert!(
            skip.predict(|tap| (tap.at != (0, 2)).then_some(0))
                .is_none()
        );
    }
}

#[test]
fn an_equal_prediction_inside_a_coded_amvp_cu_has_no_trace() {
    // VTM reports RootCbf=1, SbtIdx=0 and MotionBufL0=(-16,-48).
    // The same prediction yields 85 at (94,4) but 101 at (64,0).
    // Only the former equals its reconstructed value.
    let pictures = alongside(include_bytes!("../vtm-skip-422-wp.vvc"), BUDGET);
    let map = pictures[1].block_map().unwrap();
    let cu = map.at(94, 4).unwrap();
    assert_eq!(
        cu.rect,
        Rect {
            x: 64,
            y: 0,
            width: 32,
            height: 32
        }
    );
    assert!(!cu.skip && !cu.merge);
    assert_eq!(
        cu.motion,
        InterMotion::Translational([Some(coded(0, 0, -16, -48)), None])
    );
    assert_eq!(pictures[0].rows(0).nth(1).unwrap()[93], 152);
    assert_eq!(pictures[1].rows(0).nth(4).unwrap()[94], 85);
    assert_eq!(pictures[1].rows(0).next().unwrap()[64], 68);
    for (x, y) in [(64, 0), (94, 4)] {
        assert!(map.uni_at(UniPlane::Luma, x, y).is_none());
        assert!(map.uni_at(UniPlane::Cb, x / 2, y).is_none());
        assert!(map.uni_at(UniPlane::Cr, x / 2, y).is_none());
    }
}

#[test]
fn invalid_weighted_slice_tail_cannot_publish_partial_weights_or_references() {
    let bytes = include_bytes!("../vtm-skip-weighted.vvc");
    let valid = assemble(bytes);
    // VTM rejects the alignment bit after the last weighted CU of POC 1.
    let mut damaged = bytes.to_vec();
    damaged[1123] ^= 1;
    let broken = assemble(&damaged);
    let expected = alongside(bytes, BUDGET);
    for budget in [BUDGET, expected[2].block_map().unwrap().retained_bytes()] {
        let mut decoder = Decoder::with_block_maps(budget);
        decoder.decode(&broken[0]).unwrap().unwrap();
        let Err(DecodeError::Backend(cause)) = decoder.decode(&broken[1]) else {
            panic!("expected a damaged CABAC tail");
        };
        assert!(matches!(
            cause.source().unwrap().downcast_ref::<DecodeError>(),
            Some(DecodeError::Syntax(
                codec_vvc::VvcCodecError::InvalidField {
                    field: "rbsp_alignment_zero_bit",
                    ..
                }
            ))
        ));
        assert!(matches!(
            decoder.decode(&valid[2]),
            Err(DecodeError::MissingReference)
        ));
        for (index, au) in valid.iter().enumerate() {
            let pic = decoder.decode(au).unwrap().unwrap();
            same_picture(&pic, &expected[index]);
            if index == 1 && budget < BUDGET {
                assert_eq!(pic.block_map(), Err(BlockMapError::BudgetExceeded));
            } else if index == 2 {
                assert_eq!(pic.block_map(), expected[index].block_map());
            }
        }
    }
}

#[test]
fn skip_trace_excludes_shifted_windows_and_active_filters() {
    // VTM 24.0, QP 28, constant 128x128 10-bit 4:2:0 (300,408,408).
    // Replace the PPS before POC 1 with offsets [1,-1,0,0] or [1,1,1,1].
    // Both DPHs still match. Even a zero vector with equal coded sizes
    // and identical input and output samples is not proof of native taps.
    let shifted = include_bytes!("../vtm-skip-shift.vvc").as_slice();
    let scaled = include_bytes!("../vtm-skip-scale.vvc").as_slice();
    for (data, translation) in [(shifted, Some([-2, 0])), (scaled, None)] {
        let units = assemble(data);
        let scale = units[1]
            .config()
            .reference_geometry()
            .reference_scale(units[0].config().reference_geometry(), true)
            .unwrap();
        assert!(scale.constraints_active);
        assert_eq!(scale.translation, translation);
    }
    // Same VTM input with TestSAODisableAtPictureLevel=1 or 0. The SPS
    // permits all three filters in both cases. The pixels are identical.
    let off = include_bytes!("../vtm-skip-sao-off.vvc");
    let units = assemble(off);
    let sps = units[1].config().sequence();
    assert!(sps.sps_sao_enabled_flag && sps.sps_alf_enabled_flag && sps.sps_lmcs_enabled_flag);
    let sh = &units[1].slices()[0];
    assert_eq!(sh.controls.sh_sao_luma_used_flag, Some(false));
    assert_eq!(sh.sh_alf_enabled_flag, Some(false));
    let inactive = alongside(off, BUDGET);
    let op = inactive[1]
        .block_map()
        .unwrap()
        .uni_at(UniPlane::Luma, 0, 0)
        .unwrap();
    assert_eq!(op.motion, coded(0, 0, 0, 0));
    let sao = include_bytes!("../vtm-skip-sao.vvc").as_slice();
    assert_eq!(
        assemble(sao)[1].slices()[0].controls.sh_sao_luma_used_flag,
        Some(true)
    );
    for data in [shifted, scaled, sao] {
        let pictures = alongside(data, BUDGET);
        same_picture(&inactive[1], &pictures[1]);
        let map = pictures[1].block_map().unwrap();
        let cu = map.at(0, 0).unwrap();
        assert!(cu.skip && cu.merge && cu.hpel_if_idx.is_some());
        assert!(matches!(
            cu.motion,
            InterMotion::Translational([Some(_), None])
        ));
        assert!(map.uni_at(UniPlane::Luma, 0, 0).is_none());
        assert!(map.uni_at(UniPlane::Cb, 0, 0).is_none());
        assert!(pictures[1].hash_checks().eq([HashCheck::Compared {
            method: HashMethod::Md5,
            y: true,
            chroma: Some([true, true]),
        }]));
    }
}

#[test]
fn skip_trace_selects_weights_per_slot_inside_one_slice() {
    // VTM 24.0 lowdelay_P. Brighten the second vtm-affine-prof source by
    // 65. For POC 2, take the reconstructed left half of POC 0 and the
    // right half of POC 1 minus 64. VTM selects four zero-MV Skip CUs.
    let data = include_bytes!("../vtm-skip-weighted.vvc");
    let units = assemble(data);
    let offsets = |i: usize| {
        &units[i].slices()[0]
            .controls
            .weights
            .as_ref()
            .unwrap()
            .luma_offset_l0
    };
    assert_eq!(*offsets(1), [Some(17)]);
    assert_eq!(*offsets(2), [Some(-16), None]);
    let pictures = alongside(data, BUDGET);
    let map = pictures[2].block_map().unwrap();
    assert!(map.units().iter().all(|cu| cu.skip && cu.merge));
    for y in [63, 64] {
        assert_eq!(
            map.uni_at(UniPlane::Luma, 63, y).unwrap().motion,
            coded(1, 0, 0, 0)
        );
        assert_eq!(
            map.at(64, y).unwrap().motion,
            InterMotion::Translational([Some(coded(0, 1, 0, 0)), None])
        );
        let right = map.uni_at(UniPlane::Luma, 64, y).unwrap();
        assert_eq!(right.weight().unwrap().offset, -64);
        let predicted = right
            .predict(|tap| {
                assert_eq!(tap.at, (64, y));
                Some(pictures[1].rows(0).nth(y as usize).unwrap()[64])
            })
            .unwrap();
        assert_eq!(
            predicted.value,
            pictures[2].rows(0).nth(y as usize).unwrap()[64]
        );
        for plane in [UniPlane::Cb, UniPlane::Cr] {
            assert_eq!(map.uni_at(plane, 31, y / 2).unwrap().weight(), None);
            assert!(
                map.uni_at(plane, 32, y / 2)
                    .unwrap()
                    .weight()
                    .unwrap()
                    .signalled
            );
        }
    }
    assert_eq!(pictures[1].rows(0).nth(63).unwrap()[64], 859);
    assert_eq!(&pictures[2].rows(0).nth(63).unwrap()[63..65], &[633, 795]);
}

#[test]
fn skip_chain_has_a_single_integer_read_and_each_picture_uses_its_predecessor() {
    // VTM 24.0 encoder_lowdelay_P_vtm.cfg, 5 identical 64x64 YUV420p
    // frames (84,103,177), QP 28, internal 10 bits, DPH MD5. Disabled
    // SAO, ALF, CCALF, LMCS, deblocking, RPR, dual tree, MTS, SBT,
    // weighted prediction, affine, PROF, SbTMVP and temporal filtering.
    let data = include_bytes!("../vtm-skip-chain.vvc");
    let pictures = alongside(data, BUDGET);
    assert_eq!(pictures.len(), 5);
    for (i, pair) in pictures.windows(2).enumerate() {
        let map = pair[1].block_map().unwrap();
        let skip = map.uni_at(UniPlane::Luma, 63, 63).unwrap();
        assert_eq!(skip.motion, coded(0, i as i32, 0, 0));
        let mut count = 0;
        let result = skip
            .predict(|tap| {
                assert_eq!(tap.at, (63, 63));
                count += 1;
                Some(pair[0].rows(0).last().unwrap()[63])
            })
            .unwrap();
        assert_eq!(count, 1);
        assert_eq!(
            (
                result.filter.phase,
                result.filter.interpolated(),
                result.value
            ),
            ([0, 0], 5376, 336)
        );
        assert_eq!(result.value, pair[1].rows(0).last().unwrap()[63]);
    }
}

#[test]
fn affine_cells_match_vtm_before_prof_and_keep_the_original_cu() {
    // Synthetic 128×128 sinusoids with a 5% zoom and rotation. VTM 24.0
    // encoder_lowdelay_P_vtm.cfg, QP 28, PROF, no SbTMVP, RPR, MTS, SBT,
    // dual tree or in-loop filters. POC 1 has 14 four- and 25 six-parameter
    // affine CUs. All 39 have non-uniform MotionBufL0 in DecoderApp.
    let data = include_bytes!("../vtm-affine-prof.vvc");
    let pictures = alongside(data, BUDGET);
    let p = &pictures[1];
    assert!(p.hash_checks().eq([HashCheck::Compared {
        method: HashMethod::Md5,
        y: true,
        chroma: Some([true, true]),
    }]));
    let map = p.block_map().unwrap();
    assert_eq!(
        map.units()
            .iter()
            .filter(|cu| cu.motion == InterMotion::Subblock)
            .count(),
        39
    );
    // D_BLOCK_STATISTICS_ALL in coded 4×4 raster order: 0 for other
    // modes, 1 followed by the signed little-endian MotionBufL0 pair.
    let mut hash = Sha256::new();
    for y in (0..128).step_by(4) {
        for x in (0..128).step_by(4) {
            let cu = map.at(x, y).unwrap();
            let field = map.subblock_at(x + 3, y + 3);
            assert_eq!(cu.motion == InterMotion::Subblock, field.is_some());
            if let Some(field) = field {
                let [Some(mv), None] = field else {
                    panic!("expected only L0")
                };
                assert_eq!(mv, coded(0, 0, mv.dx_16, mv.dy_16));
                hash.update([1]);
                hash.update(mv.dx_16.to_le_bytes());
                hash.update(mv.dy_16.to_le_bytes());
            } else {
                hash.update([0]);
            }
        }
    }
    assert_eq!(
        format!("{:x}", hash.finalize()),
        "fb63a58f6de2ab07c2628a9721f6fc9149cb8b4b0ac16f4b13b9a48f235e5031"
    );
    // The same P picture still reconstructs exactly when its fields do not fit.
    assert_eq!(
        alongside(data, 16 * 1024)[1].block_map(),
        Err(BlockMapError::BudgetExceeded)
    );
}

// VTM 24.0, 64×64 synthetic motion, random access GOP16, QP 20,
// Log2ParallelMergeLevel=6, SbTMVP=1, no affine, ALF, DBF or RPR.
const SBTMVP_A1: &[u8] = include_bytes!("../vtm-sbtmvp-a1.vvc");

#[test]
fn same_region_a1_cannot_move_the_independent_collocated_block() {
    // DecoderApp D_BLOCK_STATISTICS_ALL. A1 at (31,47) points to
    // ColPic POC 4 with L1 (-96,0). It belongs to the same 64×64
    // region as this 16×16 leaf. The unshifted centre at (40,40)
    // gives L0 (+96,0) alone in all four subblocks of POC 2.
    let pictures = alongside(SBTMVP_A1, BUDGET);
    let map = pictures[2].block_map().unwrap();
    assert_eq!(
        map.at(31, 47).unwrap().motion,
        InterMotion::Translational([Some(coded(0, 0, 96, 0)), Some(coded(0, 4, -96, 0))])
    );
    let cu = map.at(32, 32).unwrap();
    assert_eq!(
        (cu.rect.x, cu.rect.y, cu.rect.width, cu.rect.height),
        (32, 32, 16, 16)
    );
    assert_eq!(
        (cu.motion, cu.merge, cu.skip),
        (InterMotion::Subblock, true, false)
    );
    assert_eq!(map.at(47, 47), Some(cu));
    assert!(map.subblock_at(31, 47).is_none());
    for y in (32..48).step_by(4) {
        for x in (32..48).step_by(4) {
            assert_eq!(
                map.subblock_at(x + 3, y + 3),
                Some([Some(coded(0, 0, 96, 0)), None])
            );
        }
    }
    assert!(map.subblock_at(64, 0).is_none());

    // Verify the native YUV even without DPH or space for the CU map.
    // Both following pictures select the corrected POC 2 as ColPic.
    let mut zero = Decoder::with_block_maps(0);
    let stripped = without_suffix_sei_from(SBTMVP_A1, 0);
    let expected = [
        (
            0,
            "d1a7fb0a18a97d32ff1210265e18496dabc7ab2eb9f60af3de33962d1949bfa2",
        ),
        (
            4,
            "f089205d0b57963332943b05efbaac013a2ff855e4de37e03bf77b3041f2f5aa",
        ),
        (
            2,
            "4da198f79ae59ef92ba98f7e08a931c4fe7f760cebbaa544717731a324ee3d3c",
        ),
        (
            1,
            "25848ea921ab309f9995979f9ad7bdc79b4cc5becaacc4388b74eb94c3715f5a",
        ),
        (
            3,
            "76cc9022f505ff2cae749f1f0ff4f6893cd6d7ffeef4645619a279cd51172d69",
        ),
    ];
    assert_eq!(
        (pictures.len(), stripped.len()),
        (expected.len(), expected.len())
    );
    for (i, (poc, digest)) in expected.into_iter().enumerate() {
        let pic = &pictures[i];
        assert_eq!(pic.poc(), poc);
        assert!(matches!(
            pic.hash_checks().next(),
            Some(HashCheck::Compared {
                y: true,
                chroma: Some([true, true]),
                ..
            })
        ));
        let bare = zero.decode(&stripped[i]).unwrap().unwrap();
        assert_eq!(bare.block_map(), Err(BlockMapError::BudgetExceeded));
        assert!(bare.hash_checks().next().is_none());
        assert_eq!(native_sha256(&bare), digest);
        assert_eq!(native_sha256(pic), digest);
    }
}

#[test]
fn parallel_subblocks_require_the_signalled_collocated_slot() {
    let frames = assemble(SBTMVP_A1);
    let mut order = super::VvcOutputOrder::default();
    let mut support = super::DecodeSupport::default();
    for (i, au) in frames.iter().enumerate() {
        let batch = order.observe(au, i).unwrap();
        let refs = &batch.references[0];
        if i == 2 {
            assert_eq!(
                au.config().sequence().sps_log2_parallel_merge_level_minus2,
                4
            );
            assert_eq!(refs.collocated, Some(refs.lists[1][0].source));
            assert_eq!(refs.collocated.unwrap().id(), Some(1));
            let mut wrong = batch.clone();
            wrong.references[0].collocated = Some(refs.lists[0][0].source);
            let mut invalid = support;
            assert!(matches!(
                invalid.advance(au, &wrong),
                Err(DecodeError::MissingReference)
            ));
            assert!(matches!(
                invalid.advance(au, &batch),
                Err(DecodeError::MissingReference)
            ));
        } else if i > 2 {
            assert_eq!(refs.collocated.unwrap().id(), Some(2));
        }
        support.advance(au, &batch).unwrap();
    }
}

#[test]
fn vtm_p_slices_follow_a_single_ctu_alf_picture() {
    let pictures = alongside(VTM, BUDGET);
    assert_eq!(
        trace_digest(&pictures[..1], true),
        "893e874c0329992c5270c5d6eff8e593dcdb8fdd3000c63f0f94a59e44fb25d9"
    );
    let first = pictures[0].block_map().unwrap();
    assert_eq!(first.units().len(), 27);
    let cu = first.at(8, 8).unwrap();
    assert_eq!(
        (cu.rect.width, cu.rect.height, cu.intra_mode),
        (16, 16, Some(0))
    );
    compare_stats(
        &pictures[1..],
        "ec00ca8598ff3bf588cf391dec120eec7667a555f2f9aa92fea9b4d70454db3b",
    );
    let map = pictures[1].block_map().unwrap();
    let first = map.at(0, 0).unwrap();
    assert_eq!(map.units().len(), 8);
    assert_eq!((first.qp_y, first.slice_qp_y), (45, 45));
    assert_eq!(
        first.motion,
        InterMotion::Translational([Some(coded(0, 0, 256, 0)), None])
    );
    assert_eq!(pictures[2].block_map().unwrap().units().len(), 7);
}

#[test]
fn vvenc_i_and_b_leaves_match_vtm_including_the_conformance_margin() {
    let pictures = alongside(CROPPED, BUDGET);
    assert_eq!(
        pictures.iter().map(Picture::poc).collect::<Vec<_>>(),
        [3, 1, 0, 2, 5, 4]
    );
    compare_stats(
        &pictures,
        "0d0859211d254b7ea6eeae9e95b7e689153a1d6de4eb48e11ffd32b040e9f1ad",
    );
    for (pic, count) in pictures.iter().zip([477, 27, 42, 30, 42, 24]) {
        let map = pic.block_map().unwrap();
        assert_eq!(map.units().len(), count);
        assert_eq!(
            (map.coded_width, map.coded_height, map.ctu_size),
            (192, 96, 128)
        );
        assert_eq!(
            map.crop,
            Rect {
                x: 0,
                y: 0,
                width: 188,
                height: 90
            }
        );
        assert_eq!(map.at(191, 95).unwrap().ctu_address, 1);
    }
    let first = pictures[0].block_map().unwrap().at(0, 0).unwrap();
    assert_eq!(
        (first.mode, first.motion),
        (Mode::Intra, InterMotion::NotInter)
    );
    assert_eq!((first.qp_y, first.slice_qp_y), (27, 22));
    // MotionBufL0/L1 have scale 16. VTM's MVL0/L1 quarter-sample
    // display values would lose the two low bits of each component.
    let motion = |pic: usize, x, y| pictures[pic].block_map().unwrap().at(x, y).unwrap().motion;
    assert_eq!(
        motion(2, 32, 0),
        InterMotion::Translational([Some(coded(1, 3, 288, 160)), Some(coded(0, 1, 384, 192))])
    );
    assert_eq!(
        motion(3, 96, 32),
        InterMotion::Translational([Some(coded(0, 1, 18, 42)), Some(coded(0, 3, -18, -42))])
    );
}

#[test]
fn multi_row_qp_and_prediction_state_match_vtm() {
    // Three synthetic 128x192 4:2:0 checkerboards. VTM 24.0 lowdelay_P,
    // QP 36, MaxCuDQPSubdiv=2, MaxDeltaQP=1, SAO=ALF=DualITree=0.
    let pictures = alongside(include_bytes!("../vtm-cu-rows.vvc"), BUDGET);
    compare_stats(
        &pictures,
        "f0e879e427359053318427c4632922953c63e03ff8c1d3d5f9bd9dbad3d8a34f",
    );
    for (pic, qp, reference) in [(&pictures[1], 43, 0), (&pictures[2], 42, 1)] {
        let first = pic.block_map().unwrap().at(0, 128).unwrap();
        assert_eq!((first.qp_y, first.slice_qp_y), (qp, qp + 1));
        assert_motion(pic, (0, 128), 0, reference, [0, 144]);
    }

    // Same source in order 0,1,2,1,0,2. VVenC 1.14.0 --preset faster
    // -t 1 -q 30 -r 24 -dph 1 --additional
    // ALF=0:CCALF=0:DualITree=0:CTUSize=128:IBC=0:SAO=0:WaveFrontSynchro=0:LMChroma=0
    let pictures = alongside(include_bytes!("../vvenc-cu-rows.vvc"), BUDGET);
    assert_eq!(pictures.len(), 6);
    compare_stats(
        &pictures,
        "91faff799b2d508a14e769e3eee2b179e849926af720f4df33613df1d86d8fc6",
    );
}

// VTM 24.0 low-delay, 512x384 10-bit 4:2:0, LCTUFast=0. Steps
// at every 64-sample boundary produce nonzero residuals on all
// planes. The second TB depends on the first TB of the same CU.
#[test]
fn large_intra_predictions_see_previous_transforms_in_i_p_and_b_slices() {
    for (bytes, count, trace, last_hash) in [
        (
            &include_bytes!("../vtm-large-intra-p.vvc")[..],
            3,
            "bd62a91c411b966718d21c6f7d131d2802d7425d9bea73a33d9dd09927c7950e",
            "7fb7c6d305d331e51b3e65aacd1b642e86d04660605ff8a6edc386201f4df9d1",
        ),
        (
            &include_bytes!("../vtm-wpp-large-intra-b.vvc")[..],
            5,
            "034b55cf8dbd441ad2c417e19fb8a936bd650b4263106a4666fe7641401c0eef",
            "e8e845b7c7057fe4331c22b8ee31c984d1622015adbf8f8eb075aa420f66f4be",
        ),
        (
            &include_bytes!("../vtm-tiles-large-intra-p.vvc")[..],
            2,
            "dad03cec4c4a51785255e1b115078d02ef4582f4c95f28e4b3e45dd07729305e",
            "92c211a01f679ccda5879d5ab218fef1e766aeab4309a86b834805f415c1b696",
        ),
    ] {
        let pictures = alongside(bytes, BUDGET);
        assert_eq!(pictures.len(), count);
        assert_eq!(trace_digest(&pictures, true), trace);
        assert_eq!(native_sha256(pictures.last().unwrap()), last_hash);
        for (i, &(x, y, qp)) in [(0, 0, 29), (256, 128, 36)].iter().enumerate() {
            let Some(pic) = pictures.get(2 * i) else {
                continue;
            };
            let map = pic.block_map().unwrap();
            let first = map.at(x, y).unwrap();
            assert_eq!((first.mode, first.qp_y), (Mode::Intra, qp));
            assert_eq!((first.rect.width, first.rect.height), (128, 128));
            assert!(std::ptr::eq(first, map.at(x + 127, y + 127).unwrap()));
        }
        // Replay the same DPB chain with no DPH and no map storage.
        // The final picture still has to use all reconstructed samples.
        let mut replay = Decoder::with_block_maps(1);
        for (i, au) in without_suffix_sei_from(bytes, 0).iter().enumerate() {
            let pic = if i + 1 == count {
                let pic = replay.decode(au).unwrap().unwrap();
                assert_eq!(pic.block_map(), Err(BlockMapError::BudgetExceeded));
                pic
            } else {
                replay.decode_without_block_map(au).unwrap().unwrap()
            };
            assert!(pic.hash_checks().next().is_none());
            for c in 0..3 {
                assert!(pictures[i].rows(c).eq(pic.rows(c)));
            }
        }
    }
}

#[test]
fn large_intra_transforms_coexist_with_bdpcm_or_ibc_in_other_cus() {
    // In the small controls only the SPS enables the extra tool. In
    // the larger pictures VTM uses BDPCM at (160,128) or IBC at (384,64).
    for (bytes, ibc, used, hash) in [
        (
            &include_bytes!("../vtm-large-intra-ibc-unused.vvc")[..],
            true,
            false,
            "f38e2737c3679c787ee706c817e849c1d061e2c0c482a83eced52f85cdc80073",
        ),
        (
            &include_bytes!("../vtm-large-intra-bdpcm-unused.vvc")[..],
            false,
            false,
            "f38e2737c3679c787ee706c817e849c1d061e2c0c482a83eced52f85cdc80073",
        ),
        (
            &include_bytes!("../vtm-large-intra-ibc.vvc")[..],
            true,
            true,
            "92a73fa27418c3e89017841cea176efb409d9f657a35839dfad606762346cf17",
        ),
        (
            &include_bytes!("../vtm-large-intra-bdpcm.vvc")[..],
            false,
            true,
            "de5ebe6938bf3bf48cfc77a7f5b575e0419a9c41f06b9c61188b4d6cfcf7c720",
        ),
    ] {
        let frames = assemble(bytes);
        let seq = frames[0].config().sequence();
        assert_eq!(seq.sps_ibc_enabled_flag, ibc);
        assert_eq!(seq.sps_bdpcm_enabled_flag == Some(true), !ibc);
        let pictures = alongside(bytes, BUDGET);
        let map = pictures[0].block_map().unwrap();
        assert_eq!(map.at(0, 0).unwrap().rect.width, 128);
        assert_eq!(map.units().iter().any(|c| c.mode == Mode::Ibc), ibc && used);
        assert_eq!(native_sha256(pictures.last().unwrap()), hash);
        for pic in &pictures {
            assert!(pic.hash_checks().eq([HashCheck::Compared {
                method: HashMethod::Md5,
                y: true,
                chroma: Some([true, true]),
            }]));
        }
    }
}

#[test]
fn max_tb32_keeps_the_intra_and_ibc_cu_boundaries() {
    // VTM 24.0, two 64x64 CUs with four 32x32 transforms apiece.
    // The first predicts across TBs. The second copies from x=0 and
    // its non-zero residual activates deblocking at x=96.
    let stream = include_bytes!("../vtm-max-tb32-ibc.vvc");
    let pictures = alongside(stream, BUDGET);
    assert_eq!(pictures.len(), 1);
    let pic = &pictures[0];
    let map = pic.block_map().unwrap();
    assert_eq!(map.units().len(), 2);
    for (x, mode) in [(0, Mode::Intra), (64, Mode::Ibc)] {
        let unit = map.at(x, 0).unwrap();
        assert_eq!(
            (unit.mode, unit.rect.width, unit.rect.height),
            (mode, 64, 64)
        );
        assert!(std::ptr::eq(unit, map.at(x + 63, 63).unwrap()));
    }
    assert!(pic.hash_checks().eq([HashCheck::Compared {
        method: HashMethod::Md5,
        y: true,
        chroma: Some([true, true]),
    }]));
    let au = &without_suffix_sei_from(stream, 0)[0];
    let sps = au.config().sequence();
    assert_eq!(sps.sps_max_luma_transform_size_64_flag, Some(false));
    assert!(sps.sps_ibc_enabled_flag);
    let bare = Decoder::with_block_maps(1).decode(au).unwrap().unwrap();
    assert_eq!(bare.block_map(), Err(BlockMapError::BudgetExceeded));
    assert_eq!(bare.hash_checks().count(), 0);
    for picture in [pic, &bare] {
        assert_eq!(
            native_sha256(picture),
            "5bb9c16beb2639d43196473ce30d1a1d2b4bcb991ef8a07dfc5e1e1f275ece99"
        );
    }
}

#[test]
fn single_tree_bdpcm_preserves_cu_boundaries_across_multiple_transforms() {
    // VTM 24.0 low-delay P, 128x128 4:2:0, QP 23. Vertical BDPCM
    // on both top chroma CUs. Each has four 16x16 chroma transforms.
    let bytes = include_bytes!("../vtm-single-tb32-bdpcm.vvc");
    let frames = alongside(bytes, BUDGET);
    let pic = &frames[0];
    let map = pic.block_map().unwrap();
    assert_eq!(map.units().len(), 4);
    for x in [0, 64] {
        let leaf = map.at(x, 0).unwrap();
        assert_eq!(leaf.mode, Mode::Intra);
        assert!(std::ptr::eq(leaf, map.at(x + 63, 63).unwrap()));
    }
    assert!(pic.hash_checks().eq([HashCheck::Compared {
        method: HashMethod::Md5,
        y: true,
        chroma: Some([true, true]),
    }]));
    let bare = &without_suffix_sei_from(bytes, 0)[0];
    let limited = Decoder::with_block_maps(1).decode(bare).unwrap().unwrap();
    assert_eq!(limited.block_map(), Err(BlockMapError::BudgetExceeded));
    assert!(limited.hash_checks().next().is_none());
    for picture in [pic, &limited] {
        assert_eq!(
            native_sha256(picture),
            "40b10d079454eaf2233b95a396d6b8330ed052f222e07ab9204d7a19d4d2c4e0"
        );
    }
}

#[test]
fn chroma_bdpcm_keeps_both_sides_of_a_single_tree_edge_unfiltered() {
    // Same source and settings as vvenc-cu-rows, keeping LMChroma on.
    // VTM 24.0 shows BDPCMChroma=2 on the 8x8 CU at (104,80). Its
    // upper and right neighbours are local dual-tree chroma blocks.
    const STREAM: &[u8] = include_bytes!("../vvenc-bdpcm.vvc");
    let pictures = alongside(STREAM, BUDGET);
    compare_stats(
        &pictures,
        "243712bba1c09bc33ece674b9c8aef3ebc26dbe0cec7373e851b816962a64557",
    );
    let first = &pictures[0];
    let cu = first.block_map().unwrap().at(104, 80).unwrap();
    assert_eq!(
        (cu.rect.width, cu.rect.height, cu.qp_y, cu.intra_mode),
        (8, 8, 31, Some(50))
    );
    // Independent yuv420p10le reconstruction, Cb vertical / Cr horizontal.
    assert_eq!(&first.rows(1).nth(43).unwrap()[55..57], &[704, 614]);
    for y in [39, 40] {
        assert_eq!(&first.rows(2).nth(y).unwrap()[53..55], &[645, 379]);
    }

    // Strip every DPH. The same pixels must reach both the caller
    // and the following B pictures even with no collection budget.
    let stripped = without_suffix_sei_from(STREAM, 0);
    assert_eq!(stripped.len(), 6);
    for mut decoder in [Decoder::default(), Decoder::with_block_maps(0)] {
        let mut hash = Sha256::new();
        for au in &stripped {
            let pic = decoder.decode(au).unwrap().unwrap();
            assert!(pic.hash_checks().next().is_none());
            for c in 0..3 {
                for &v in pic.rows(c).flatten() {
                    hash.update(v.to_le_bytes());
                }
            }
        }
        assert_eq!(
            format!("{:x}", hash.finalize()),
            "db48516e96e10e9357b715cd44a0887648f54b6fb58acf3d70bd906a0b24062d"
        );
    }
}

pub(super) fn without_suffix_sei_from(stream: &[u8], start: usize) -> Vec<VvcAccessUnit> {
    let mut assembler = VvcAccessUnitAssembler::default();
    let mut stripped = Vec::new();
    for (i, au) in assemble(stream).into_iter().enumerate() {
        for (nal, _) in au.units() {
            if i < start || nal.header().nal_unit_type != VvcNaluType::SuffixSeiNut {
                stripped.extend(assembler.push(nal.clone(), ()).unwrap());
            }
        }
    }
    stripped.extend(assembler.finish().unwrap());
    stripped
}

// VVenC 1.14.0, same options as vvenc-bdpcm except WaveFrontSynchro=1
// and DualITree=1. Input is synthetic checkerboards 0,0,0,flat,1,1,
// with all planes of the flat source at 128. VTM 24.0 verifies every DPH.
const BDPCM_WPP: &[u8] = include_bytes!("../vvenc-bdpcm-wpp.vvc");

#[test]
fn row_decoder_keeps_chroma_and_block_maps_with_ibc_and_bdpcm_enabled() {
    // VTM 24.0 DecoderApp -d 10. The native single-tree dispatcher
    // changed two Cb and four Cr samples with SAO enabled on this IDR.
    let sao = include_bytes!("../vvenc-bdpcm-sao.vvc");
    for au in [assemble(sao), without_suffix_sei_from(sao, 0)] {
        for budget in [0, 4 * BUDGET] {
            let mut decoder = Decoder::with_block_maps(budget);
            let pic = decoder.decode(&au[0]).unwrap().unwrap();
            assert_eq!(pic.poc(), 3);
            assert_eq!(
                native_sha256(&pic),
                "c1148c29671c6f030f5d71787547dec4f0f2aba857e44fc35e60fc40bafca43a"
            );
            if budget > 0 {
                assert_eq!(pic.block_map().unwrap().units().len(), 1425);
            }
        }
    }
    // Exercise both trees, the DPB across RADL and CRA, and ALF.
    for (bytes, count, blocks) in [
        (VVENC, 12, 471),
        (include_bytes!("../vvenc-cra.vvc").as_slice(), 37, 1581),
        (
            include_bytes!("../vvenc-all-intra.vvc").as_slice(),
            12,
            1074,
        ),
        (include_bytes!("../vvenc-hdr.vvc").as_slice(), 5, 607),
    ] {
        let pictures = alongside(bytes, BUDGET);
        assert_eq!(pictures.len(), count);
        assert_eq!(
            pictures
                .iter()
                .map(|p| p.block_map().unwrap().units().len())
                .sum::<usize>(),
            blocks
        );
    }
}

#[test]
fn wpp_retains_chroma_edges_without_a_hash_or_block_map() {
    // VTM 24.0, native planes in decoding order. Without the CU-level
    // BDPCM decisions the fifth picture differed at 4 Cb and 12 Cr samples.
    let expected = [
        (
            3,
            "cae8b5e4e7ad11eb60a0519b3a3b4eb738e7fd68dea438991dfeb1188f2b800a",
        ),
        (
            1,
            "70779f78f2f9e14d37a23a8871e4cba6cbfb0f4c63e4baff40e2b4a1bbf5bf4a",
        ),
        (
            0,
            "0bb767d25c2a4afea15d28c73e041e75ebfde68eb93143c3608ac17b6ffa12dd",
        ),
        (
            2,
            "0bb767d25c2a4afea15d28c73e041e75ebfde68eb93143c3608ac17b6ffa12dd",
        ),
        (
            5,
            "d34129dd371048090f8d541a59c6ec24ff64b23209b6c5b984462f22b8b401ad",
        ),
        (
            4,
            "4a5a7f58693c4d20e6ff0b5c195f542bd2e307fc65d3c3d484031679a9adb68f",
        ),
    ];
    for start in [0, 4, expected.len()] {
        let units = without_suffix_sei_from(BDPCM_WPP, start);
        assert_eq!(units.len(), expected.len());
        let mut plain = Decoder::default();
        let mut limited = Decoder::with_block_maps(0);
        let mut observed = Decoder::with_block_maps(4 * BUDGET);
        for (i, au) in units.iter().enumerate() {
            let pic = plain.decode_without_block_map(au).unwrap().unwrap();
            assert_eq!(pic.poc(), expected[i].0);
            assert_eq!(native_sha256(&pic), expected[i].1);
            if i < start {
                assert!(pic.hash_checks().eq([HashCheck::Compared {
                    method: HashMethod::Md5,
                    y: true,
                    chroma: Some([true, true]),
                }]));
            } else {
                assert!(pic.hash_checks().next().is_none());
            }
            let zero = limited.decode(au).unwrap().unwrap();
            same_picture(&pic, &zero);
            assert_eq!(zero.block_map(), Err(BlockMapError::BudgetExceeded));
            let mapped = observed.decode(au).unwrap().unwrap();
            same_picture(&pic, &mapped);
            assert_eq!(
                mapped.block_map().unwrap().units().len(),
                [6, 1110, 3, 3, 1134, 3][i]
            );
        }
    }
    for mut decoder in [
        Decoder::default(),
        Decoder::with_block_maps(0),
        Decoder::with_block_maps(BUDGET),
    ] {
        // Single-tree I, WPP and BDPCM enabled, but deblocking leaves
        // constant planes invariant. Synthetic 8-bit Y/Cb/Cr = 65/144/115.
        let flat = assemble(include_bytes!("../vvenc-bdpcm-flat.vvc"));
        let pic = decoder.decode(&flat[0]).unwrap().unwrap();
        assert!(pic.hash_checks().next().is_none());
        assert_eq!(
            native_sha256(&pic),
            "80cb254d326748304686a950aab6e8839ca64eb26940479e57c31c90325e964d"
        );
    }
}

#[test]
fn wpp_reports_each_hash_independently_after_reconstructing_chroma_edges() {
    let units = assemble(BDPCM_WPP);
    let check = |crc: &[u8]| {
        let mut assembler = VvcAccessUnitAssembler::default();
        let mut pictures = Vec::new();
        for (i, au) in units[..2].iter().enumerate() {
            for (nal, _) in au.units() {
                pictures.extend(assembler.push(nal.clone(), ()).unwrap());
                if i == 1 && nal.header().nal_unit_type == VvcNaluType::SuffixSeiNut {
                    let extra = VvcNalUnit::try_new(nal.header(), crc.to_vec().into()).unwrap();
                    pictures.extend(assembler.push(extra, ()).unwrap());
                }
            }
        }
        pictures.extend(assembler.finish().unwrap());
        let mut decoder = Decoder::default();
        decoder.decode(&pictures[0]).unwrap().unwrap();
        decoder.decode(&pictures[1])
    };
    let md5 = HashCheck::Compared {
        method: HashMethod::Md5,
        y: true,
        chroma: Some([true, true]),
    };
    // A luma-only CRC does not cover this colour picture.
    let invalid = check(&[0x84, 4, 1, 0x80, 0x75, 0x27, 0x80])
        .unwrap()
        .unwrap();
    assert!(
        invalid
            .hash_checks()
            .eq([md5, HashCheck::Invalid(HashError::Components)])
    );
    // Second declaration for POC 1 from the identical VVenC encode
    // with -dph 2. Damage exactly one component at a time.
    for damaged in [None, Some(0), Some(1), Some(2)] {
        let mut crc = [0x84, 8, 1, 0, 0x75, 0x27, 0x34, 0xf1, 0x6c, 0xf8, 0x80];
        if let Some(i) = damaged {
            crc[4 + 2 * i] ^= 1;
        }
        let expected = [
            md5,
            HashCheck::Compared {
                method: HashMethod::Crc,
                y: damaged != Some(0),
                chroma: Some([damaged != Some(1), damaged != Some(2)]),
            },
        ];
        let pic = check(&crc).unwrap().unwrap();
        assert!(pic.hash_checks().eq(expected));
        assert!(pic.hash_checks().eq(expected));
    }
}

const WPP_INTER_MTS: &[u8] = include_bytes!("../vtm-wpp-inter-mts.vvc");
const WPP_TS_INTER: &[u8] = include_bytes!("../vtm-wpp-ts-inter-rrc.vvc");

fn check_inter_mts(stream: &[u8], offsets: &[u32], trace: &str, pixels: [&str; 3]) -> Vec<Picture> {
    let frames = assemble(stream);
    assert_eq!(
        frames[0]
            .config()
            .sequence()
            .sps_explicit_mts_inter_enabled_flag,
        Some(true)
    );
    let pictures = check_rows(stream, offsets, trace, pixels);
    replay_last_with_map(&frames, &pictures);
    let stripped = without_suffix_sei_from(stream, 0);
    assert_eq!(stripped.len(), pixels.len());
    for mut decoder in [
        Decoder::default(),
        Decoder::with_block_maps(0),
        Decoder::with_block_maps(BUDGET),
    ] {
        for (frame, expected) in stripped.iter().zip(pixels) {
            let pic = decoder.decode(frame).unwrap().unwrap();
            assert_eq!(native_sha256(&pic), expected);
            assert!(pic.hash_checks().next().is_none());
        }
    }
    pictures
}

#[test]
fn inter_mts_follows_the_coded_transform_and_preserves_reference_samples() {
    // VTM 24.0 low-delay P, 64x64 synthetic checkerboards with an
    // increasing sinusoidal residual. QP 24, MTS=2, RPR=SBT=SAO=ALF=0.
    // POC 1 has two coded 32x64 inter CUs and no mts_idx. POC 2 starts
    // with an 8x8 inter CU using DST-VII in both directions.
    check_inter_mts(
        include_bytes!("../vtm-mts-inter.vvc"),
        &[],
        "3f304922cdcaef67b05c944893941df57414dbbaadd542d35295fa6ac39409e7",
        [
            "4da7b0ce71abb761af39f25315789dd2e54cdd9792753e80a9709c5f4b6b7361",
            "42c7ee8419b795cac236aec4d6b2f3ff89fca750aefac6f6d47a83ac6ce20e32",
            "36a9f284a441c90dd5ace5a18fa4dc847032c036a5284b96e8dff53df565829d",
        ],
    );

    // VTM 24.0, 128x128 low-delay P at QP 24. Each CTU has four
    // 16x16 sinusoidal residuals with mts_idx 1, 2, 3, 4 in raster
    // order. Twelve also code chroma. All four POC 2 skips use POC 1.
    let pictures = check_inter_mts(
        WPP_INTER_MTS,
        &[40],
        "4442f084741cf6f7003de4edf8da3558aab57a078e485dfeed8f92d8218317e3",
        [
            "cde10c035ef3d5015bb5f020304e74a822a1a72a60b3f09fa77c91c297eacfb9",
            "4694fa31a5cb9fbffc24c341add7d5be0a975c54946a4f91f08e88c86489ef00",
            "4694fa31a5cb9fbffc24c341add7d5be0a975c54946a4f91f08e88c86489ef00",
        ],
    );
    let explicit = pictures[1]
        .block_map()
        .unwrap()
        .units()
        .iter()
        .filter_map(|cu| (cu.mts_idx != 0).then_some(cu.mts_idx));
    assert!(explicit.eq([1, 2, 3, 4].repeat(4)));
    let last = pictures[2].block_map().unwrap().units();
    assert_eq!(last.len(), 4);
    assert!(
        last.iter().all(|cu| cu.skip
            && cu.motion == InterMotion::Translational([Some(coded(0, 1, 0, 0)), None]))
    );
}

#[test]
fn inter_mts_keeps_the_signalled_kernel_pair_after_resampling() {
    // VTM 24.0, QP 23/30/29, switching 128 -> 64 -> 128 each
    // picture. The first two 32x16 CUs at POC 1 use mts_idx 2 and 3
    // with chroma residuals. POC 2 samples the first one at half scale.
    let pictures = check_inter_mts(
        include_bytes!("../vtm-rpr-inter-mts.vvc"),
        &[],
        "8e13d69e58f793f3b9cf8cdb5411abeecf7a90e966a6bd18b4bfb2a6240d6d01",
        [
            "64469ce34b02bc28bb62f711ca4b467623dd0247d8e8ecf1339c170e5b24a297",
            "1ca1d6f1018d5820db6d87adfa5f208e583a08f410039949801e251e5564780a",
            "dfe2e35b12ce5cde02115ade942ec24fbeb541baae34fb648afb9b274c3185d7",
        ],
    );
    assert_eq!(pictures[1].size(), (64, 64));
    assert_eq!(pictures[2].size(), (128, 128));
    for y in [0, 16] {
        let cu = pictures[1].block_map().unwrap().at(0, y).unwrap();
        assert_eq!((cu.rect.width, cu.rect.height), (32, 16));
        assert_eq!(
            cu.motion,
            InterMotion::Translational([Some(coded(0, 0, 0, 0)), None])
        );
    }
    assert_eq!(
        pictures[2].block_map().unwrap().at(0, 0).unwrap().motion,
        InterMotion::Translational([Some(coded(0, 1, -16, 0)), None])
    );
}

#[test]
fn regular_residual_coding_with_transform_skip_never_consumes_mts_bins() {
    // VTM 24.0, lossless 64x64 WPP. The first 16x4 intra CU and
    // four 32x32 inter CUs have non-DC coefficients coded by regular
    // residual_coding(). Luma transform skip still suppresses mts_idx.
    let intra = include_bytes!("../vtm-wpp-ts-intra-rrc.vvc");
    let unit = &assemble(intra)[0];
    assert_eq!(
        unit.config().sequence().sps_explicit_mts_intra_enabled_flag,
        Some(true)
    );
    assert_eq!(
        unit.slices()[0]
            .controls
            .sh_ts_residual_coding_disabled_flag,
        Some(true)
    );
    let picture = alongside(intra, BUDGET);
    assert_eq!(
        native_sha256(&picture[0]),
        "024f7f83a411aaddd406ab7420e034f7c52fa22166af66a1b9a473f79d85b1b0"
    );
    assert_eq!(
        trace_digest(&picture, true),
        "b02ddc2a07475e8754da8f8a4e50012d9fc72ea2f08ffb53d480aa23cbff6e12"
    );

    assert_eq!(
        assemble(WPP_TS_INTER)[1].slices()[0]
            .controls
            .sh_ts_residual_coding_disabled_flag,
        Some(true)
    );
    check_inter_mts(
        WPP_TS_INTER,
        &[155],
        "edb0f6d0d94d677ae5bcdd729a0594dd83a633ee620653e62d63658f874a31b6",
        [
            "6dbe569b84a1d89ce7b64b7dcb3d3746b2f40b2cc1572267bfa1c33f3d1ebc65",
            "0633dbbbdf31c7cc9daec1dcd30fbfc4d67fdfb851ad12561a0a902e6d29dc6f",
            "0633dbbbdf31c7cc9daec1dcd30fbfc4d67fdfb851ad12561a0a902e6d29dc6f",
        ],
    );
}

#[test]
fn wavefront_checks_explicit_inter_mts_at_the_coded_transform() {
    // VTM 24.0 low-delay P, synthetic flat 128x128, QP 32, CTUSize=64,
    // MTS=2, WaveFrontSynchro=EntryPointsPresent=1, SAO=ALF=RPR=0.
    // Every CU is 64x64. No mts_idx is present in either P picture.
    check_rows(
        include_bytes!("../vtm-mts-wpp.vvc"),
        &[9],
        "5a80eafbfd8e35d7ab4bec6d1204cf7d5c0261892edd72c067951d7fc92e08d1",
        [
            "049f0dbad32e785bf6fdae8ef9bc9c1ae23ac0bdfe8fc662a15fafc3bf5f0f52",
            "23f02bb636c7b77029cb9a6f6118edae32e1b6eaffab53fe17523966e7356394",
            "96a3ad72d3bf75d50e7c8a6e2da959157601af5be54e5dbf421b0a21689fcd7f",
        ],
    );
}

#[test]
fn three_row_resampling_clears_history_but_preserves_neighbours_and_qp() {
    let pictures = alongside(rpr::ROWS, BUDGET);
    assert_eq!(pictures.len(), 3);
    for (pic, expected) in pictures.iter().zip([
        "87cca9b06af84e83247a1d8c907e52a715515f0054809bcbcce45b073c978b17",
        "38234b25291576a0408a3817c8c936a0426f1c5baa0911da86a53487933a774c",
        "a112be652e7f61702af3717898e784ff56e740838a3d0ad2161c6bc02bdd7c92",
    ]) {
        assert_eq!(native_sha256(pic), expected);
    }
    compare_stats(
        &pictures[1..],
        "e0275b55756973cc13c09af0816da93aeec4f7faad5bd9beaf3a9c248f73cfd1",
    );
    assert_motion(&pictures[1], (0, 128), 0, 0, [336, -144]);
    for y in [128, 256] {
        assert_motion(&pictures[2], (0, y), 1, 0, [112, 48]);
    }
}

#[test]
fn b_slices_select_the_resampled_picture_from_either_list() {
    let pictures = alongside(rpr::BI, BUDGET);
    compare_stats(
        &pictures[1..],
        "fb3182836e9c982402fe65545a4e4c7cbe496e63c94546ea8dbd40395f3ac110",
    );
    let map = pictures[2].block_map().unwrap();
    assert_eq!(
        map.at(24, 0).unwrap().motion,
        InterMotion::Translational([Some(coded(1, 0, 16, 32)), Some(coded(0, 1, 64, 16))])
    );
    assert_eq!(
        map.at(24, 16).unwrap().motion,
        InterMotion::Translational([Some(coded(0, 1, 16, 32)), Some(coded(1, 0, 16, 32))])
    );
    assert_eq!(
        native_sha256(&pictures[2]),
        "07bbb9d0bd3dd411b03a6ebdb1c7a76f12278db4ad4a014e000d78092d4e7856"
    );

    let pictures = alongside(rpr::LIST_ONE, BUDGET);
    compare_stats(
        &pictures[1..],
        "5996dfe9660a2b148df769a10ca0d438a7a4f27e4dd44bad62b640c558f506f9",
    );
    let map = pictures[2].block_map().unwrap();
    // VTM reports 14 L1-only CUs and 90 bidirectional CUs. The latter
    // include 50 unequal-weight blends and 40 equal-weight averages.
    assert_eq!(
        map.units()
            .iter()
            .filter(|u| matches!(u.motion, InterMotion::Translational([None, Some(_)])))
            .count(),
        14
    );
    assert_eq!(
        map.at(0, 0).unwrap().motion,
        InterMotion::Translational([None, Some(coded(0, 1, 64, 16))])
    );
    assert_eq!(
        map.at(64, 64).unwrap().motion,
        InterMotion::Translational([Some(coded(0, 0, 16, 32)), Some(coded(0, 1, 12, 32))])
    );
    assert_eq!(
        native_sha256(&pictures[2]),
        "feaabd0e54d723c83350ee8652c9b718633c9042441660fc364410dfdb0f9a96"
    );
}

#[test]
fn scaled_motion_uses_explicit_weights_in_the_slice_or_picture_header() {
    for (bytes, in_ph, stats) in [
        (
            rpr::WEIGHTED_P,
            false,
            "ef0538f5bc2737a5665f90c677780654e2cc3e251bc6be84322a284226ca7455",
        ),
        (
            rpr::WEIGHTED_B,
            true,
            "1ead04fec0c1dd4cfdc8a380d0eda6cac5400d448f04582fd127bad96befbc4d",
        ),
    ] {
        let units = assemble(bytes);
        assert_eq!(units.len(), 3);
        let au = &units[2];
        assert_eq!(au.slices().len(), 1);
        assert_eq!(au.config().picture().grid.is_some(), in_ph);
        let ph = au.picture_header().weights.as_deref();
        let sh = au.slices()[0].controls.weights.as_deref();
        assert_eq!((ph.is_some(), sh.is_some()), (in_ph, !in_ph));
        let table = ph.or(sh).unwrap();
        assert_eq!(table.luma_log2_weight_denom, 6);
        assert_eq!(table.delta_luma_weight_l0, [Some(-11), Some(-24)]);
        assert_eq!(table.luma_offset_l0, [Some(7), Some(27)]);
        assert_eq!(table.delta_chroma_weight_l0[1], Some([-16; 2]));
        if in_ph {
            assert_eq!(table.delta_luma_weight_l1, table.delta_luma_weight_l0);
            assert_eq!(table.luma_offset_l1, table.luma_offset_l0);
        } else {
            assert!(table.delta_luma_weight_l1.is_empty());
        }
        let pictures = alongside(bytes, BUDGET);
        compare_stats(&pictures[1..], stats);
        for (pic, digest) in pictures.iter().zip([
            "786f2f04d7a27f79034cab428cb77445f034430612faf9494f89a688676fe601",
            "947372beb85e6280831e03ab3615b30971c02448928e9913c56374613d489edf",
            "a613f366b02ab56dc5ff4f3fa48a1029bd614bde561782343c901c05f5cd4ad8",
        ]) {
            assert_eq!(native_sha256(pic), digest);
        }
    }
}

#[test]
fn resampled_inter_residuals_follow_each_transform_unit() {
    // VTM 24.0 low-delay P, 128x128 4:2:0, QP 32, synthetic ramps and
    // stripes. Same scaling windows as WEIGHTED_P, WeightedPredP=0,
    // TransformSkip=0, MTS=1, SBT=1, SBTFast64WidthTh=1. The first
    // stream has no LMCS. The second maps both sides of each SBT split.
    let sbt = include_bytes!("../vtm-rpr-sbt.vvc");
    let pictures = alongside(sbt, BUDGET);
    compare_stats(
        &pictures[1..],
        "52ebd30c875ee34b783fee8f683107aa937c0e900450aa18e067e85c0075d438",
    );
    // VTM reports SbtIdx=1, SbtPos=1. Only the right 8x32 TU has
    // coefficients and uses the implicit Table 40 luma transform.
    let map = pictures[2].block_map().unwrap();
    assert_eq!(
        map.at(88, 96).unwrap().rect,
        Rect {
            x: 80,
            y: 96,
            width: 16,
            height: 32
        }
    );
    assert_eq!(
        native_sha256(&pictures[2]),
        "8dfb26f3cc486a60353b068e920a9c263a770402af84d924f194b3e213e81861"
    );

    let mapped = include_bytes!("../vtm-rpr-sbt-lmcs.vvc");
    let pictures = alongside(mapped, BUDGET);
    compare_stats(
        &pictures[1..],
        "d268e8697d9feef64e81f83135e932ec82e452bf858e4806c65b904ce6711598",
    );
    assert_eq!(
        native_sha256(&pictures[2]),
        "0fb0951766b043b5e1888db743c9c5d904a65ef26b155d6f3de49b4dd25bcc25"
    );

    // SBT=MTS=0 and LMCS chroma scaling. Each P picture has one
    // inter CU, with four independently coded 64x64 luma TUs and
    // their 32x32 chroma pairs. TU splits must not split CU evidence.
    let tiled = include_bytes!("../vtm-rpr-tu.vvc");
    let units = assemble(tiled);
    assert_eq!(
        units[1].picture_header().ph_chroma_residual_scale_flag,
        Some(true)
    );
    let pictures = alongside(tiled, BUDGET);
    compare_stats(
        &pictures[1..],
        "d48c7443df650d11817d6a9485f342e04bb9d41afc41a2dd2835d31869adc344",
    );
    for pic in &pictures[1..] {
        let map = pic.block_map().unwrap();
        assert_eq!(map.units().len(), 1);
        assert_eq!(
            map.units()[0].rect,
            Rect {
                x: 0,
                y: 0,
                width: 128,
                height: 128
            }
        );
    }
    assert_eq!(
        native_sha256(&pictures[2]),
        "0a7b19567c06cc2fba375984c29723f7542ed53e2b84de150f4f434279df78c0"
    );
}

#[test]
fn resampled_residuals_share_the_selected_scaling_and_lmcs_sets() {
    let units = assemble(rpr::SCALING_LIST);
    assert_eq!(units.len(), 3);
    for au in &units {
        let ph = au.picture_header();
        assert_eq!(ph.ph_lmcs_aps_id, Some(0));
        assert_eq!(ph.ph_scaling_list_aps_id, Some(0));
        assert_eq!(ph.ph_chroma_residual_scale_flag, Some(true));
        assert_eq!(
            au.config()
                .aps()
                .iter()
                .filter(|a| au.references_aps(a))
                .count(),
            2
        );
    }

    // POC 1 has four luma TUs in one CU. POC 2 uses rectangular TUs
    // and joint Cb-Cr, with distinct scaling lists for the two planes.
    let pictures = alongside(rpr::SCALING_LIST, BUDGET);
    compare_stats(
        &pictures[1..],
        "fd7264bb2991347f36abeefb9c50d6c4ae238e0a60b7daf6e9042226c96d8b74",
    );
    let mut decoder = Decoder::with_block_maps(0);
    let stripped = without_suffix_sei_from(rpr::SCALING_LIST, 0);
    assert_eq!(stripped.len(), pictures.len());
    for ((picture, input), expected) in pictures.iter().zip(&stripped).zip([
        "0869fd92aeeed1fda913278e16b5e9315a74c99d5e0be23e16e65c56996788e2",
        "0b69b3816c42ace29070c7258aff02db0d3471cf9c67696758bab81361341c1a",
        "7448bc89229f67d67b231df2223cef302964ce677346b16a289b2af1142c7d26",
    ]) {
        assert_eq!(native_sha256(picture), expected);
        let unverified = decoder.decode(input).unwrap().unwrap();
        assert_eq!(unverified.block_map(), Err(BlockMapError::BudgetExceeded));
        assert_eq!(unverified.hash_checks().count(), 0);
        assert_eq!(native_sha256(&unverified), expected);
    }
}

// Same VTM 24.0 setup and PPS windows as WEIGHTED_TILES. Invert
// a luma patch spanning x=64 on both P pictures to introduce nonzero
// motion and residuals. Disable loop filtering across the two tiles.
const RPR_EDGES: &[u8] = include_bytes!("../vtm-rpr-wp-edges.vvc");
const EDGE_TRACE: &str = "bc898eb74f0a9281b8c485e9f07d65067e157aeea638d694c55e7bcc4651cb1c";

// QP 26. Modulate all three planes with a moving checkerboard and
// sawtooth. TileColumnWidthArray=2, TileRowHeightArray=1, SAO and
// WaveFrontSynchro on. DecoderApp's D_REC_CB_LUMA_LF and CHROMA_LF
// differ from the final POC 1 on 4819 Y, 1114 Cb and 1110 Cr samples.
const RPR_WPP_SAO: &[u8] = include_bytes!("../vtm-rpr-wpp-sao.vvc");

// RPR_WPP_SAO with DeblockingFilterDisable=1 and filtering across tiles.
const RPR_SAO_ACROSS: &[u8] = include_bytes!("../vtm-rpr-sao-across.vvc");
// VTM 24.0 QP 31. Shift the reconstructed IDR up/down two samples
// across y=64 and attenuate vertical edges before encoding the P frames.
// Both inter PPSs enable cross-tile filtering. POC 1 has four uncoded
// leaves with vertical MVs +32 and -32, followed by EO on luma.
const RPR_DBF_SAO: &[u8] = include_bytes!("../vtm-rpr-dbf-sao.vvc");
// VTM 24.0 as above, ISP=0. Add opposing ±6 patches across y=64,
// use PPS Cb/Cr offsets -4/+3, slice offsets and a CU adjustment
// list [-3/+1]. The PPS omits the joint offset and its list. Six of
// twenty inter CUs use the joint chroma transform. On POC 1
// VTM changes 132 Y samples at deblocking and 4988 at SAO, 20 at both.
const RPR_JOINT_DBF: &[u8] = include_bytes!("../vtm-rpr-joint-dbf.vvc");
// VTM 24.0. Repeat RPR_WPP_SAO at QP 31 with MTS=1, SBT=1,
// SBTFast64WidthTh=1, TransformSkip=0. VTM traces 26 SBT splits.
const RPR_TILE_SBT: &[u8] = include_bytes!("../vtm-rpr-tile-sbt.vvc");
// As RPR_JOINT_DBF, QP 29, DualITree=0, Log2MaxTbSize=5, no CU offset
// lists. Both pictures contain an uncoded 64×16 CU at (0,80).
const RPR_TILE_SKIP: &[u8] = include_bytes!("../vtm-rpr-tile-skip.vvc");
// RPR_TILE_SKIP with MinQTNonISlice=64, MaxMTTHierarchyDepth=0.
// The top-left inter CU has four 32x32 TUs. Only the lower pair
// has coded Y. The remaining 32x32 CUs use implicit edge splits.
const RPR_TILE_SPLIT32: &[u8] = include_bytes!("../vtm-rpr-tile-split32.vvc");
// VTM 24.0 QP 30, vertically mirrored ramp with a moving DC offset in
// each quadrant. Two 128×128 tiles. Both P pictures use two inter CUs,
// each with four 64×64 transform units and joint chroma residuals.
const RPR_TILE_TU: &[u8] = include_bytes!("../vtm-rpr-tile-tu.vvc");

#[test]
fn tiled_resampling_uses_one_slice_and_two_real_cabac_subsets() {
    const IDR: &str = "69233642a0e75b82b462e82532b16ba05dd1ac6cc28ab2bd1cfd65b6b80e74ca";
    const IDR_TRACE: &str = "242875dd54d94d98f0a491e9f6b5f1454b9729b458772df4a68ed2d546b31b11";
    const IDR_SPLIT32: &str = "d6c4ff72feef61fd17056c5d94a551e36feacd1a8123062e09e1c4c808044469";
    for (stream, intra, trace, hashes) in [
        (
            rpr::WEIGHTED_TILES,
            IDR_TRACE,
            "684915b794053834067ac28b20edde6780f920bfa1072cbfe7c67f1e3d18c351",
            [
                IDR,
                "fe2f041478dd4c300643e5e648de2deb0d5e00dd42b66d567d5a23f8edb721dd",
                "d9eb2cb34a7e70d87ebe42ac302f61f806ece5e1c01a2e19fe660c81269bdf30",
            ],
        ),
        (
            RPR_EDGES,
            IDR_TRACE,
            EDGE_TRACE,
            [
                IDR,
                "c962e0526ce482f7c37c5198f9466e55361d88449b623c694279fc8d05cee03d",
                "47b858ec324e9c922cfbb9fce917fcf1b43b78d022a8adfb16ca221c91296edb",
            ],
        ),
        (
            RPR_WPP_SAO,
            "dcb1b0db60d505fec8c4ac628a28d1c91f8cae548ee20bdd9ed8fff61a0f0c4c",
            "fdd2104467e3c850910deef5beb16a19e0a85c47a7477f153d1dc6b37ae709d7",
            [
                "874ee1d734de22f52d6e049d6e00f04635ebfc1a804d62c42452c3c9fb605c62",
                "8932c77037d591edd6d4d170c5df7d338a283d8676d3bca4d9b35a021048ecd2",
                "4ca4cca68cd80815f125b37ef3fb6e7e4fb358f5be61f4951b76a8e7859d445a",
            ],
        ),
        (
            RPR_SAO_ACROSS,
            "b5c49ad05d47eee89c1f030e3a4b8378aa15d854e58cbf6fa284478ddbcea356",
            "2c1799d54f1057833ff38c0e0f914ac51a658b210cd13d3ab066dc0fe4ae59f5",
            [
                "f3bbaa46274206f1937cdca03d06f7f7078002bf8016706b32b04db04dc194a3",
                "86ada469014070b2a17da59af3310a44a01c4b773a1989f158218646016d3e9f",
                "0468403e295bf0ca2eca9966f25d72e1965c382c3beced1f101e9170ea5ac4ab",
            ],
        ),
        (
            RPR_JOINT_DBF,
            "1a6638872fe4c9ee7ded971cca5495907b87a56bfcfefc87aa9cbadf023f4989",
            "2b06d3681652de096eff3b0a1a1b0a81bcec71363e8e93cd64f257bded215b92",
            [
                "a09cfefd55048e5fc58b36274b0950759829f7460e2cb900b01c1b11b02f8f4d",
                "4bddf6e3583fb851e6f949e7f24593d8b397e45bbc1b8dbb3a23715e64815f65",
                "0c06dd597576607a07870468d84af91ec65573341f291a7311ecfb08458cbee2",
            ],
        ),
        (
            RPR_TILE_SBT,
            "afbfbd0dcc795864979a3e93fedf053150d3a5c1db3a3a5c1557476121c232f0",
            "9d55b1ca67a044b1b11fddfb09270335e850c74035d703b4c0ef4ac376051a98",
            [
                "605bebbf2107d67abeeac0eacfbf6bd61b76b786fd6e2a875c7aad02891b52f0",
                "5761dfe6201008460fde4a7e6e0fd942c97d25a33a8de3afbf0041dfbd70a709",
                "060569c141bd37865c1230da9603cff9b2dab87ea35c2c60c6b7be7dd99ebfa2",
            ],
        ),
        (
            RPR_TILE_SKIP,
            IDR_SPLIT32,
            "97285710227b36118bfe26f77e2b326e840d0f37e7062cc17aa676d53018120a",
            [
                "38eada88fbabb956e8c661f3dbaeb8dfb1fc893b495ad3b9136863d8f6bf9641",
                "90ad4a429204e85fa146f20b2f72b17ad4abfbd7c6c1e944be1759be57f8905e",
                "621cb1c1322f6705970849d45546538ca16f52c52b60cd207f4d4eed9eb49ce6",
            ],
        ),
        (
            RPR_TILE_SPLIT32,
            IDR_SPLIT32,
            "54cca50e38e4be013279d851f6fbf59192527db3a755ed3cb35161582e2b926d",
            [
                "38eada88fbabb956e8c661f3dbaeb8dfb1fc893b495ad3b9136863d8f6bf9641",
                "62a5f275912995a795635a8e38c8f37331e2d7fb90ac168b03218ee47379b678",
                "9378df2369df1eb4789737be2ebb0bb4a2a20531bb5d4457ede7d67cb57ebcb8",
            ],
        ),
        (
            RPR_TILE_TU,
            "cf19fe073dded9aa104e1b2ea65a5a7b444d9b7876c36c9f92d6af98e665185e",
            "eac0d77f82ccdde7bebea1bc137521a2666d316ab506d332d703ad27d5653bcb",
            [
                "6414479c9cc00ce70237fa821f401973790a9a612ab8af89688fabdaa0655dd5",
                "ea93d4e19885471b8aa2f0a4666e3bcd2b6496a2d7249059937571f2948bb24d",
                "73aca0b735e56c6d74ccefa69c6b2efd73504bf10b4263fb7dbebb7e6b14ac43",
            ],
        ),
        (
            RPR_DBF_SAO,
            "f3b528a9c79e10cd4d195e9b814249b3eb91c9eb8f4fcab9226dd31c8588750c",
            "5b1b349fac191a917d003be9b027ad55deb7c4306f4fe4686532c58f1dcb27d5",
            [
                "adb6005925a19e5fcb73b37b7ec194d45c0bdd07d2da6aa75af3b3b5d63a0620",
                "1b3e28e0443a0e9b1897e4cb306409b7f45d7813bcb585ba6d0808d8dae93072",
                "159fe1f0b9ab41aedd5a2e9fc749f0d933ec40119ac2b1d4faac73000280d2af",
            ],
        ),
    ] {
        let pictures = alongside(stream, BUDGET);
        assert_eq!(pictures.len(), 3);
        assert_eq!(trace_digest(&pictures[..1], true), intra);
        assert_eq!(trace_digest(&pictures[1..], true), trace);
        let mut order = super::VvcOutputOrder::default();
        let mut support = super::DecodeSupport::default();
        let mut zero = Decoder::with_block_maps(0);
        for ((au, pic), hash) in assemble(stream).iter().zip(&pictures).zip(hashes) {
            assert_eq!(au.slices().len(), 1);
            assert_eq!(
                au.slices()[0].controls.sh_entry_point_offset_minus1.len(),
                1
            );
            support
                .advance(au, &order.observe(au, ()).unwrap())
                .unwrap();
            // The original split32 control has no suffix SEI on its
            // inter pictures. Verify the VTM pixel digest in all cases.
            let has_hash = stream != RPR_TILE_SPLIT32 || pic.poc() == 0;
            assert!(
                pic.hash_checks()
                    .eq(has_hash.then_some(HashCheck::Compared {
                        method: HashMethod::Md5,
                        y: true,
                        chroma: Some([true, true]),
                    }))
            );
            assert_eq!(native_sha256(pic), hash);
            let other = zero.decode(au).unwrap().unwrap();
            assert_eq!(other.block_map(), Err(BlockMapError::BudgetExceeded));
            same_picture(pic, &other);
        }
    }
}

// VTM 24.0 low-delay P. Two one-column tiles, two WPP rows per
// tile. The original flat control has no suffix hashes on P frames.
const WPP_TILES: &[u8] = include_bytes!("../vtm-rpr-wpp-rows.vvc");
// Use RPR_JOINT_DBF's 96x96 input at QP 31 with vertical tiles,
// no CU quantizer adjustments, weighted prediction and SAO. WPP
// context 294 (SaoMergeFlag) is 1 at both second-row starts on POC 1
// in VTM's D_CABAC trace. DPHs use the three DecoderApp outputs.
const WPP_IMPLICIT: &[u8] = include_bytes!("../vtm-rpr-wpp-implicit.vvc");
// Use a denser checkerboard and enable entry offsets and ISP. The
// two P pictures contain 319 luma CUs and 36 separate chroma CUs.
const WPP_DENSE: &[u8] = include_bytes!("../vtm-rpr-wpp-dense.vvc");
// WPP_IMPLICIT as a single 2x2 tile without WPP. D_CABAC for POC 1
// shows a nonzero Y offset followed by left, up and left SAO merges.
const SAO_WIDE: &[u8] = include_bytes!("../vtm-rpr-sao-wide.vvc");
// rpr::ROWS with SAO enabled. The 192x288 -> 96x144 -> 192x288
// transitions exercise partial CTUs at both right and bottom edges.
const SAO_SWITCH: &[u8] = include_bytes!("../vtm-rpr-rows-sao.vvc");

fn explicit_entries() -> Vec<u8> {
    // These four byte runs are the only differences in DecoderApp's
    // verified control encoded with EntryPointsPresent=1 (SPS + 3 SH).
    let bytes = WPP_IMPLICIT;
    [
        &bytes[..16],
        &[0xf4],
        &bytes[17..164],
        &[0xf8, 0xa8, 0, 0xfd, 0x47, 0xa0],
        &bytes[165..1444],
        &[0x72, 0x6b, 0xb4],
        &bytes[1445..1581],
        &[0x39, 0x3a, 0x66],
        &bytes[1582..],
    ]
    .concat()
}

// VTM 24.0, ENABLE_HIGH_BITDEPTH, 24 Hz, decoded-picture MD5.
// Reference digests cover visible Y, Cb, Cr as little-endian u16 in
// DecoderApp output order. The low-delay GOP has no reordered pictures.
// 400: 136x104 moving texture, ALF. 420: 104x88 low-delay B, MaxTb32.
// 422/444: smooth 32-sample steps, QP 32, transform skip off, MaxTb32.
// Their split chroma TBs are 16x32 and 32x32 respectively. The 444
// picture includes a WPP restart and a partial right and bottom CTU.
#[test]
fn native_rows_use_the_actual_chroma_grid_and_inter_neighbours() {
    use codec_vvc::VvcChromaFormat::*;
    for (stream, format, depth, hashes) in [
        (
            include_bytes!("../vtm-rows-gray-12.vvc").as_slice(),
            Monochrome,
            12,
            &[
                "791c9456fb22f6661b0d5eb4304761917779fc89193783c54e226b74cc127e99",
                "950851c50f03fcb0a9d48664ef0b9e32046f69acd53e429972b26631220ed12c",
                "ced190a3ce6279c622f6504953c88ea2365d710369c91f2cc45d9fa43273b563",
                "9388158a5422348598f805852cc85ee5c503f68b8a6555ed081482b7c7c8eea0",
            ][..],
        ),
        (
            include_bytes!("../vtm-rows-affine-32.vvc").as_slice(),
            Yuv420,
            10,
            &[
                "db44235c6d9c2c1ef53272a738c8206393ea5be9ca9f91782f599d3098ddeb4b",
                "cc10a8e08d6ca8d2f20014a6dd91e310d7013e2a9100e7d059f3b458279d6840",
                "8885e5bbc133c840568a898913aaed093c3c721f467e3c4d36750e7ad7b6d4e6",
                "c7f3a26e6886224c43e53c02e97035d7885dfea3b96c26df369b226502acbf28",
            ][..],
        ),
        (
            include_bytes!("../vtm-rows-422-32.vvc").as_slice(),
            Yuv422,
            12,
            &[
                "2f03f10f802ebe58f7a5ca906d93ce609db7af755805ad9544c8d8f17f580dff",
                "d0af534add0d6cc9971547f8f8a0639ef76328012cdf7b755b27551d1af43ff9",
            ][..],
        ),
        (
            include_bytes!("../vtm-rows-444-wpp.vvc").as_slice(),
            Yuv444,
            10,
            &["4b774f8a58dea5b5d30c563c9a5e8935c8165d4efe87a77ab198c89c8f6d0407"][..],
        ),
    ] {
        let pictures = alongside(stream, BUDGET);
        let bare = without_suffix_sei_from(stream, 0);
        assert_eq!(pictures.len(), hashes.len());
        assert_eq!(bare.len(), pictures.len());
        let mut decoder = Decoder::with_block_maps(0);
        for ((pic, hash), au) in pictures.iter().zip(hashes).zip(&bare) {
            assert_eq!(pic.chroma_format(), format);
            assert_eq!(pic.bit_depth(), depth);
            assert_eq!(native_sha256(pic), *hash);
            assert!(!pic.block_map().unwrap().units().is_empty());
            assert_eq!(
                pic.hash_checks().collect::<Vec<_>>(),
                [HashCheck::Compared {
                    method: HashMethod::Md5,
                    y: true,
                    chroma: (format != Monochrome).then_some([true, true]),
                }]
            );
            let unverified = decoder.decode(au).unwrap().unwrap();
            assert!(unverified.hash_checks().next().is_none());
            assert_eq!(native_sha256(&unverified), *hash);
        }
    }
}

#[test]
fn cabac_rows_preserve_local_dual_trees_and_merge_sao_before_reference_reuse() {
    const SAO_TRACE: &str = "0d189be03721e5c11b324c22c00cc7e2ec129efae5c16fa41bebee695d9850cf";
    const SAO_PLANES: [&str; 3] = [
        "1a1e2c1f1e7e86ff152b077325e70e62dcfd4a12639a5f0e5eb495ea9046a612",
        "f93845bdd521c38d1bf772a09420085b510e1f7848b261db7ad144bf5d2a439e",
        "a6eff74160d8ffd96d84c8281dfbaa260ccdbc41fbc0dd2f41f0d19ff1f0ed60",
    ];
    let entries = explicit_entries();
    for (stream, offsets, trace, pixels) in [
        (
            WPP_TILES,
            &[1, 1, 1][..],
            "684915b794053834067ac28b20edde6780f920bfa1072cbfe7c67f1e3d18c351",
            [
                "69233642a0e75b82b462e82532b16ba05dd1ac6cc28ab2bd1cfd65b6b80e74ca",
                "fe2f041478dd4c300643e5e648de2deb0d5e00dd42b66d567d5a23f8edb721dd",
                "d9eb2cb34a7e70d87ebe42ac302f61f806ece5e1c01a2e19fe660c81269bdf30",
            ],
        ),
        (WPP_IMPLICIT, &[][..], SAO_TRACE, SAO_PLANES),
        (&entries[..], &[13, 7, 6][..], SAO_TRACE, SAO_PLANES),
        (
            WPP_DENSE,
            &[504, 268, 293][..],
            "808fb99174dac77740151b424a6ad3f858327b21c030137955ea4263520a00e9",
            [
                "ce7ea580ff4893a37220f76c21e21b07fd5291d7fb10a321db6936f86786be74",
                "52851297dd73f0afdf1efd6d1177f5aa17353cc342c06b37a057218323249d9e",
                "f881f18bb172353c2a0c03bf4da5af13feeeb3d0a819941c23d842345cfab02f",
            ],
        ),
        (
            SAO_WIDE,
            &[][..],
            "51870a8368b61d1cacee5c40e9e2d09c89520de51b1e1bb9f3c7ba5c03990ede",
            [
                "13f8a7242bd08319ad62b153647250aef0e1cbdd55234ade2b356cbee5fb7c11",
                "77644cd10130cce5a2aa29c0c3b4736e02067c41249cfe2fc202240eed12bf86",
                "eed767cf9dd886a94bea3fd5bf8106f2a53f73f69db9c78bc144087f1e44aebe",
            ],
        ),
        (
            SAO_SWITCH,
            &[][..],
            "b110f1baa36d9fced5b101e2e611d0fe16513ba1130c15c3f2a0eeb807d68f27",
            [
                "3e60e7136ffb6c615dd544cec5e13d0693717305c99a08a0b7e82a002a239016",
                "abdec11586ddd0301e215b98ed1a0fd78cabad4d57ee865f73f887b704889b15",
                "eb906157569143d81ee6a76c149257ff021529a8388bf01ff6a2b977d65ee6da",
            ],
        ),
    ] {
        check_rows(stream, offsets, trace, pixels);
    }
}

pub(super) fn check_rows<const N: usize>(
    stream: &[u8],
    offsets: &[u32],
    trace: &str,
    pixels: [&str; N],
) -> Vec<Picture> {
    let frames = assemble(stream);
    let pictures = alongside(stream, BUDGET);
    assert_eq!(frames.len(), N);
    assert_eq!(
        frames[1].slices()[0].controls.sh_entry_point_offset_minus1,
        offsets
    );
    assert_eq!(trace_digest(&pictures[1..], true), trace);
    let mut order = super::VvcOutputOrder::default();
    let mut support = super::DecodeSupport::default();
    let mut tiny = Decoder::with_block_maps(1);
    for (i, (au, pic)) in frames.iter().zip(&pictures).enumerate() {
        let batch = order.observe(au, ()).unwrap();
        support.advance(au, &batch).unwrap();
        if stream == WPP_AMVP && i == 2 {
            // VTM keeps two active slots for the same scaled picture.
            assert!(
                batch.references[0].lists[0]
                    .iter()
                    .filter(|r| r.active)
                    .map(|r| r.source.poc())
                    .eq([Some(1), Some(0), Some(0)])
            );
        }
        assert_eq!(native_sha256(pic), pixels[i]);
        if i == 0 || stream != WPP_TILES {
            assert!(
                pic.hash_checks().eq([HashCheck::Compared {
                    method: HashMethod::Md5,
                    y: true,
                    chroma: (pic.chroma_format() != codec_vvc::VvcChromaFormat::Monochrome)
                        .then_some([true, true])
                }])
            );
        }
        let bare = tiny.decode(au).unwrap().unwrap();
        if i > 0 {
            assert_eq!(bare.block_map(), Err(BlockMapError::BudgetExceeded));
        }
        same_picture(pic, &bare);
    }
    pictures
}

// VTM 24.0 low-delay P, 10-bit 4:2:0, DualITree=0, no ALF or CU QP
// deltas. A 9x9 checkerboard with moving luma and chroma gradients.
// WPP_I (152x136) has three CTU rows, SAO, two explicit offsets,
// a separate PH and two following P pictures. WPP_I32 (96x120)
// has implicit offsets, an embedded PH, MIP and ISP. SAO_I128
// (104x152) has a single CTU column and keeps one CABAC stream.
const WPP_I: &[u8] = include_bytes!("../vtm-wpp-i.vvc");
const WPP_I32: &[u8] = include_bytes!("../vtm-wpp-i32.vvc");
const SAO_I128: &[u8] = include_bytes!("../vtm-sao-i128.vvc");

// The same 4:2:0 input pattern with DualITree=1. The 152x152 picture
// at CTU size 128 has four complete and five partial 64x64 regions.
// The 32x32 and 128x128 configurations also enable MIP, ISP and LFNST.
const WPP_DUAL_I: &[u8] = include_bytes!("../vtm-wpp-dual-i.vvc");
const WPP_DUAL_I32: &[u8] = include_bytes!("../vtm-wpp-dual-i32.vvc");
const WPP_DUAL_I128: &[u8] = include_bytes!("../vtm-wpp-dual-i128.vvc");
const WPP_DUAL_TRACE: &str = "52646b920a82f0a998a484207ec2ed00073256470b6fe5097e5c476249dc0a85";

// VTM 24.0. WPP_DUAL_I re-encoded with ALF on all components.
// The CC-ALF inputs derive chroma from horizontal and vertical luma
// differences. D_SYNTAX reports both cross-component filters active
// in all CTUs. At (64,64) the 144x144 single-tree picture selects
// the second Cr filter. The 136x56 picture signals the filters in
// the PH, without primary chroma ALF, SAO or WPP.
const WPP_ALF_I: &[u8] = include_bytes!("../vtm-wpp-alf-i.vvc");
const WPP_CC_I: &[u8] = include_bytes!("../vtm-wpp-ccalf-i.vvc");
const PH_CC_I: &[u8] = include_bytes!("../vtm-ph-ccalf-i.vvc");

// VTM 24.0, MaxTbSizeY=32, four tiles in a single rectangular slice.
// The 144x144 and 304x288 pictures use chroma CCLM and leave a partial
// CTU in the bottom right tile. The 192x160 pair omits entry offsets.
const TILE_I_QP: &[u8] = include_bytes!("../vtm-tb32-tile-qp.vvc");
const TILE_ALF_FIXED: &[u8] = include_bytes!("../vtm-tile-alf-fixed.vvc");
const TILE_CC_PH: &[u8] = include_bytes!("../vtm-tile-ccalf-ph.vvc");
const TILE_I_IMPLICIT: &str = "b91b82cf14b62481f311831d16d75fc6cab103f7394371f5dc4755c3668d1431";

// VTM 24.0. Three one-row tiles each contain one full-size
// transform in the IDR. The 144x144 gradient uses four tiles,
// no WPP, SAO or ALF, and no explicit entry offsets.
const TILE_IMPLICIT_P: &[u8] = include_bytes!("../vtm-tile-implicit-p.vvc");
const TILE_TB64_P: &[u8] = include_bytes!("../vtm-tile-tb64-p.vvc");
const TILE_CTU32_B: &[u8] = include_bytes!("../vtm-tile-ctu32-b.vvc");

#[test]
fn intra_rows_keep_cabac_and_pixels_independent_of_observation() {
    for (stream, ctu, entries, count, trace, digest) in [
        (
            WPP_I,
            64,
            &[1475, 1385][..],
            745,
            "84edd43a82137c9966f7b1a3a80a67e58d88a774619b04e2ef0141da1a067f26",
            "4a9f3b54bb41fac1f2765c166269b6c2cc9da6a2d4448b5b2b096fbe8caad41b",
        ),
        (
            WPP_I32,
            32,
            &[][..],
            404,
            "47dc53e5dd5655b989e41814eb8de29f445ac1c30983654b50c0374f83a6f900",
            "7b8558bc935f26b0a3c859224c5a5653ff06db1f9beef818cdd8d41e9a5c24be",
        ),
        (
            SAO_I128,
            128,
            &[][..],
            485,
            "b3ff26207ad1f3caa28247f3fed23c9a9ec9baf14f2b538987d2e4ae9f00acdc",
            "9bcb590001f2192d2f120e94293def85a0aeac0ea8ed3f76e56a6641b25283cf",
        ),
        (
            WPP_DUAL_I,
            64,
            &[1432, 1343][..],
            760,
            WPP_DUAL_TRACE,
            "6b5dacb27a2588a6f48d6ccfa46d808ff0e46aac0d477eeb8efab1c06a738cb2",
        ),
        (
            WPP_DUAL_I32,
            32,
            &[][..],
            372,
            "d0632ebd1cc6b29160d801173bf2646e867da74c28db2ee8208483c9889e9b34",
            "5c008b400020437469ad84976a33d08ac9b3834e1f4fbe4f953afaaa1447fd41",
        ),
        (
            WPP_DUAL_I128,
            128,
            &[2726][..],
            709,
            "ea68b57d0aaac9309cc006b879c71450703e0b2f5570fcd8dceb8f8c42b8ad95",
            "67fe2be59ba38afa64e62043991fe3752fae6108615690dfd58a72b87350a432",
        ),
        (
            WPP_ALF_I,
            64,
            &[1432, 1344][..],
            760,
            WPP_DUAL_TRACE,
            "2e26ab8d5a066968f214985d7a066d6c3787992d8d92390632f51c32006c3b65",
        ),
        (
            WPP_CC_I,
            64,
            &[][..],
            950,
            "db71552d06b62c90eb453a83a4425cbe1110362c03d110a8f120e77a74ac50ae",
            "2ac59716be1451321569245c5d30ce4d5b4cfce28d45d0c05fca46ba27ced655",
        ),
        // VTM 24.0 global dual tree, 304x288 CTU128. The chroma
        // tree has its own 64x32 CUs and uses QP indices and CCLM.
        (
            include_bytes!("../vtm-dual-tb32-tile-qp.vvc").as_slice(),
            128,
            &[197, 103, 36, 25, 44][..],
            88,
            "a055ccb97158b6c57795adb777a9bdba80d2d12f68ee8265e48ae786ab7e718c",
            "a3b01558dc67d83bea5e2eaa66fb81db51af662fa6ce65faefe8e2628acb6265",
        ),
        // Same luma partitions as the 192x160 single-tree pair,
        // with implicit tile boundaries and no WPP.
        (
            include_bytes!("../vtm-dual-tb32-tile-rows.vvc").as_slice(),
            64,
            &[][..],
            58,
            TILE_I_IMPLICIT,
            "f37e31325fef5183117b8fd562eafb4915ce70a1acf23b16fc1e1ab58df1b5d9",
        ),
        // Four tiles, 104x88 with partial CTUs and CC-ALF on Cb.
        (
            include_bytes!("../vtm-tile-ctu32-ccalf.vvc").as_slice(),
            32,
            &[553, 557, 345, 333, 410][..],
            358,
            "e7a8eb504a625c630460bcf512d295020ce07371fe8dc90c224d490df6c3b0db",
            "24770081ff9a8c7b611d41f0c258a1bb7068d1e341b365a0484cd9a8466fe951",
        ),
        (
            TILE_IMPLICIT_P,
            64,
            &[][..],
            54,
            "2cfea01e54fdf0c0e4dd084d3774d7d24b5b70a417f27dd4c512c96d36280828",
            "d1179048aaea62dd769188220db9654837aadfd01cd9ceafee30d57b75fd4459",
        ),
        (
            TILE_TB64_P,
            64,
            &[258, 14][..],
            3,
            "2b09fc97962023a0a61df8e5978eb70bf050b93acdb2d148ed36cff2bffdda39",
            "7f92ebc6d7e97f009dfcccadd4cbb5874a5ee5e63c4a693104f73cac9adf42d4",
        ),
        (
            TILE_CTU32_B,
            32,
            &[184, 11][..],
            3,
            "6d39e59e209a26850449357224fa25376a0b8034b91c7ad01061877b0c5c6935",
            "d90d3b5c0b54ea154541a1b3035cc503c8222e8828072e22da78d2dcbfd8371c",
        ),
        (
            TILE_ALF_FIXED,
            64,
            &[513, 243, 545][..],
            243,
            "21bb771b43485693e833b2782e48545a8e6626702b4aa60a4cb3d2769235678e",
            "6827b4cfdbff840db4bd32df3a8293b6d12ff832fd0128f7183f9f5ba1bd47aa",
        ),
        (
            TILE_CC_PH,
            64,
            &[1070, 1062, 1028][..],
            841,
            "21214cee7bc6bf8b29f223438d682515c68f5797f956d0e48c86d5b1986f6794",
            "115ea0261f63a3ea138216863fcc042a5dceca052b97f5c2a37e9ef6a52e5a47",
        ),
        (
            include_bytes!("../vtm-tile-alf-128.vvc").as_slice(),
            128,
            &[220, 117, 33, 27, 44][..],
            94,
            "6438f7c3f81963f07134ddb8d400a5a9e77b458d460792bcebda591791e84354",
            "abf4a7ded5da175006e570efd61d7a1fd872425d1331da623b7337967b85adf8",
        ),
        (
            TILE_I_QP,
            64,
            &[133, 26, 13, 9, 20][..],
            46,
            "1229ee6f496f91480c6d6198e2380a7a06021d040927fbfe034332bf35a491ae",
            "beadae5b52bdb15e554e123edf695f8268afb545e7a5b0257ba1ae746d02831f",
        ),
        (
            include_bytes!("../vtm-tb32-tile-128.vvc").as_slice(),
            128,
            &[200, 104, 34, 26, 41][..],
            94,
            "c007656a5a5c2e9369e496a1fa06a3d06857c5ae18da738e1f8f859c44c774a4",
            "4c436443fb4cc280d9d404d9b280e1dc73598f92ae9472ce7b4f175580d22b24",
        ),
        (
            include_bytes!("../vtm-tb32-tile-rows.vvc").as_slice(),
            64,
            &[][..],
            58,
            TILE_I_IMPLICIT,
            "11844793b5c15eecc482feb183b07f7119ef8f19fa1cfc0955eb95c50fa22978",
        ),
        (
            include_bytes!("../vtm-tb32-tile-wpp.vvc").as_slice(),
            64,
            &[][..],
            58,
            TILE_I_IMPLICIT,
            "cee9f09e4d3b2b4803282f7d6052f012c456f3a4ef737f665f3d6f8991e11679",
        ),
        (
            PH_CC_I,
            64,
            &[][..],
            323,
            "2a649deb2a2491e1f10c06a198ab5f053c705ae06f0cf2364df438a86ac0337d",
            "aa0a1476de6b43b9f5cdc142812a6941875714e0e3ff831195466e989f34d74b",
        ),
    ] {
        let pictures = alongside(stream, BUDGET);
        let frames = assemble(stream);
        assert_eq!(
            frames[0].slices()[0].controls.sh_entry_point_offset_minus1,
            entries
        );
        assert_eq!(trace_digest(&pictures[..1], true), trace);
        assert_eq!(native_sha256(&pictures[0]), digest);
        let map = pictures[0].block_map().unwrap();
        assert_eq!((map.ctu_size, map.units().len()), (ctu, count));
        assert!(
            map.units()
                .iter()
                .all(|cu| { cu.mode == Mode::Intra && cu.motion == InterMotion::NotInter })
        );
        if stream == WPP_I32 {
            // MIP has no ordinary angular mode.
            assert_eq!(map.at(24, 28).unwrap().intra_mode, None);
        }
        if stream == TILE_TB64_P || stream == TILE_CTU32_B {
            let seq = frames[0].config().sequence();
            assert_eq!(
                seq.sps_max_luma_transform_size_64_flag,
                (ctu == 64).then_some(true)
            );
            for (x, cu) in (0..).step_by(ctu as usize).zip(map.units()) {
                assert_eq!(
                    cu.rect,
                    Rect {
                        x,
                        y: 0,
                        width: ctu,
                        height: ctu
                    }
                );
            }
        }
        let mut tiny = Decoder::with_block_maps(1);
        let mut replay = Decoder::with_block_maps(BUDGET);
        for (frame, expected) in frames.iter().zip(&pictures) {
            assert!(expected.hash_checks().eq([HashCheck::Compared {
                method: HashMethod::Md5,
                y: true,
                chroma: Some([true, true]),
            }]));
            let limited = tiny.decode(frame).unwrap().unwrap();
            let hidden = replay.decode_without_block_map(frame).unwrap().unwrap();
            if expected.poc() == 0 {
                assert_eq!(limited.block_map(), Err(BlockMapError::BudgetExceeded));
            }
            assert_eq!(hidden.block_map(), Err(BlockMapError::Disabled));
            same_picture(expected, &limited);
            same_picture(expected, &hidden);
        }
    }
}

#[test]
fn tiled_intra_with_ibc_or_bdpcm_stays_on_native_dispatch() {
    // VTM 24.0, 176x80 CTU64 and 104x88 CTU32. Each SPS enables
    // one of the two tools excluded from separate intra traversal.
    for (bytes, ibc, digest) in [
        (
            include_bytes!("../vtm-tile-bdpcm-i.vvc").as_slice(),
            false,
            "6d2d631662cd7aaa83eb4ee2123589d4a341623ed112f0160f6d05356257b47c",
        ),
        (
            include_bytes!("../vtm-tile-ibc-i.vvc").as_slice(),
            true,
            "3992b19d7a098819315ba53d8619c0f085c5088509e597608c3f9fd15d20e4fd",
        ),
    ] {
        let au = &assemble(bytes)[0];
        let seq = au.config().sequence();
        assert_eq!(seq.sps_ibc_enabled_flag, ibc);
        assert_eq!(seq.sps_bdpcm_enabled_flag, Some(!ibc));
        let picture = &alongside(bytes, BUDGET)[0];
        assert_eq!(native_sha256(picture), digest);
        let map = picture.block_map().unwrap();
        check_index(map);
        assert_eq!(map.units().len(), if ibc { 27 } else { 45 });
        assert!(map.units().iter().all(|cu| cu.slice_index == 0));
    }
}

#[test]
fn native_tile_bdpcm_reports_hash_failures_independently_of_reconstruction() {
    let bytes = include_bytes!("../vtm-tile-bdpcm-i.vvc");
    let bare = &without_suffix_sei_from(bytes, 0)[0];
    let mut order = super::VvcOutputOrder::default();
    let batch = order.observe(bare, ()).unwrap();
    super::DecodeSupport::default()
        .advance(bare, &batch)
        .unwrap();
    let plain = Decoder::default().decode(bare).unwrap().unwrap();
    assert!(plain.hash_checks().next().is_none());
    assert_eq!(
        native_sha256(&plain),
        "6d2d631662cd7aaa83eb4ee2123589d4a341623ed112f0160f6d05356257b47c"
    );

    // Flip only the final MD5 octet for Cr in the suffix SEI.
    let mut wrong = bytes.to_vec();
    wrong[bytes.len() - 2] ^= 0x10;
    let pictures = alongside(&wrong, BUDGET);
    let changed = &pictures[0];
    assert_eq!(native_sha256(changed), native_sha256(&plain));
    assert!(changed.hash_checks().eq([HashCheck::Compared {
        method: HashMethod::Md5,
        y: true,
        chroma: Some([true, false]),
    }]));
}

#[test]
fn tile_alf_clips_both_sides_of_each_boundary_without_dbf_or_sao() {
    // VTM 24.0 checkerboards with chroma from luma differences.
    // The first stream uses two tile columns, the second a 2x2 grid.
    // With DBF and SAO off the control isolates ALF and CC-ALF.
    for (stream, expected, hash) in [
        (
            TILE_ALF_FIXED,
            [[123, 0, 0], [200, 0, 0], [65, 0, 0], [110, 0, 0]],
            "f9ba24842197e6eddbaa11c0dbff80e0e4d47a370526fcebf97ff1230763ce8e",
        ),
        (
            TILE_CC_PH,
            [[136, 78, 56], [307, 69, 64], [239, 101, 80], [394, 86, 87]],
            "67b2705b020b16e207126415e0e68bacca526e4c48dfe31263f62aa39612c241",
        ),
    ] {
        let first = &assemble(stream)[0];
        assert!(!first.config().sequence().sps_sao_enabled_flag);
        assert_eq!(
            first.config().picture().pps_deblocking_filter_disabled_flag,
            Some(true)
        );
        if stream == TILE_ALF_FIXED {
            let sh = &first.slices()[0];
            assert_eq!(sh.sh_alf_enabled_flag, Some(true));
            assert!(sh.sh_alf_aps_id_luma.is_empty());
            assert!(first.config().aps().is_empty());
        } else {
            let ph = first.picture_header();
            assert_eq!(ph.ph_alf_aps_id_luma, [7]);
            assert_eq!(ph.ph_alf_aps_id_chroma, Some(7));
            assert_eq!(
                (ph.ph_alf_cc_cb_aps_id, ph.ph_alf_cc_cr_aps_id),
                (Some(7), Some(7))
            );
            let stripped = first
                .units()
                .iter()
                .filter(|(nal, _)| nal.header().nal_unit_type != VvcNaluType::PrefixApsNut)
                .map(|(nal, _)| nal.clone())
                .collect();
            assert!(matches!(
                VvcAccessUnit::try_new(None, stripped),
                Err(codec_vvc::VvcCodecError::MissingParameterSet {
                    kind: "ALF APS",
                    id: 7
                })
            ));
        }
        let mut isolated = stream.to_vec();
        isolated[127] ^= 0x08;
        let control = &without_suffix_sei_from(&isolated, 0)[0];
        let grid = control.config().picture().grid.as_ref().unwrap();
        assert_eq!(grid.pps_loop_filter_across_tiles_enabled_flag, Some(false));
        let decode = |frame| {
            Decoder::with_block_maps(BUDGET)
                .decode(frame)
                .unwrap()
                .unwrap()
        };
        let filtered = decode(first);
        let local = decode(control);
        assert_eq!(filtered.block_map(), local.block_map());
        assert_eq!(native_sha256(&local), hash);
        // Count the differences in raster CTU order. Include both
        // components on every side of the horizontal and vertical edges.
        let mut changes = [[0; 3]; 4];
        for (plane, size) in [64, 32, 32].into_iter().enumerate() {
            for (y, (a, b)) in filtered.rows(plane).zip(local.rows(plane)).enumerate() {
                for (x, (p, q)) in a.iter().zip(b).enumerate() {
                    changes[2 * (y / size) + x / size][plane] += usize::from(p != q);
                }
            }
        }
        assert_eq!(changes, expected);
    }
}

#[test]
fn intra_tile_edges_filter_samples_without_splitting_the_coding_units() {
    // VTM 24.0, SAO and DBF enabled, chroma QP lists, ISP and MIP.
    // Change only pps_loop_filter_across_tiles_enabled_flag and drop
    // the superseded decoded picture hash.
    let frames = assemble(TILE_I_QP);
    let mut isolated = TILE_I_QP.to_vec();
    isolated[127] ^= 0x80;
    let control = without_suffix_sei_from(&isolated, 0);
    let first = |frame: &VvcAccessUnit, across| {
        let grid = frame.config().picture().grid.as_ref().unwrap();
        assert_eq!(grid.pps_loop_filter_across_tiles_enabled_flag, Some(across));
        Decoder::with_block_maps(BUDGET)
            .decode(frame)
            .unwrap()
            .unwrap()
    };
    let filtered = first(&frames[0], true);
    let local = first(&control[0], false);
    assert_eq!(filtered.block_map(), local.block_map());
    let map = filtered.block_map().unwrap();
    for y in [0, 64] {
        assert_eq!(
            map.at(127, y + 63).unwrap().rect,
            Rect {
                x: 64,
                y,
                width: 64,
                height: 64
            }
        );
    }
    assert_eq!(changed_samples(&filtered, &local), [1247, 527, 572]);
    assert_eq!(
        native_sha256(&local),
        "cd2d995e659764ca5e366d44d707dc93e2f9f94653eddd6ac4800e9c3141b139"
    );
}

// MaxTsSize changes the CABAC grammar even for a zero skip flag.
// Compare against a MaxTsSize=16 encode, and check the entire reference
// chain without a suffix hash which could otherwise mask a bad decode.
fn compare_tiled_skip(stream: &[u8], expected: &[Picture]) {
    let full = alongside(stream, BUDGET);
    assert_eq!(full.len(), expected.len());
    assert_eq!(trace_digest(&full, true), trace_digest(expected, true));
    let bare = without_suffix_sei_from(stream, 0);
    assert_eq!(
        bare[0]
            .config()
            .sequence()
            .sps_log2_transform_skip_max_size_minus2,
        Some(3)
    );
    assert_eq!(bare.len(), full.len());
    for mut decoder in [
        Decoder::default(),
        Decoder::with_block_maps(0),
        Decoder::with_block_maps(BUDGET),
    ] {
        for ((au, actual), reference) in bare.iter().zip(&full).zip(expected) {
            same_picture(reference, actual);
            let pic = decoder.decode(au).unwrap().unwrap();
            assert!(pic.hash_checks().next().is_none());
            assert_eq!(native_sha256(&pic), native_sha256(actual));
        }
    }
}

#[test]
fn tiled_intra_skip_syntax_depends_on_the_transform_limit() {
    // The first 64x64 CU codes Y residuals in its 32x32 TUs. VTM
    // produces identical pictures with MaxTsSize = 16 and 32. Only
    // the latter has a transform_skip_flag to consume for each Y TU.
    for (supported, stream, trace, pixels) in [
        (
            include_bytes!("../vtm-tb32-tile-ts16.vvc").as_slice(),
            include_bytes!("../vtm-tb32-tile-ts32.vvc").as_slice(),
            "d16cc992b07e2b0f33bf556dd8691fd09614b8fd679e41b7c2d366bf2f429590",
            "17ca887a9772758117ae62a427edfa367c3e74893a006b64837843c416af1ead",
        ),
        (
            include_bytes!("../vtm-dual-tb32-tile-ts16.vvc").as_slice(),
            include_bytes!("../vtm-dual-tb32-tile-ts32.vvc").as_slice(),
            "77a06bc362421ae9f0174dd17fafcadf63b48ef2e9a76cbd75efc5f334f90771",
            "46f95bc68d3a0fa83a9d38db0662321320da0ec4880319ab77e29e2af252558d",
        ),
    ] {
        let pictures = alongside(supported, BUDGET);
        assert_eq!(trace_digest(&pictures, true), trace);
        assert_eq!(native_sha256(&pictures[0]), pixels);
        compare_tiled_skip(stream, &pictures);
    }
}

#[test]
fn dual_intra_tiles_filter_both_trees_before_the_next_reference() {
    // VTM 24.0, 192x192 → 96x96 → 192x192 → 96x96. The first
    // picture has 56 luma CUs and nine 64x64 chroma CUs (luma units).
    // Six WPP subsets across four tiles have no explicit lengths.
    let stream = include_bytes!("../vtm-dual-tb32-tile-rpr.vvc");
    let pixels = [
        "533794a884675c9ee146cc4c04ace8e973d21585fd0bbb2b90049a637b237ad2",
        "dfa88d354121ecd38613781bc84aa4e3974bcbf72a7725e635ea64a6c08313d4",
        "4365df59e5ca36053936b9e0f1479106177f55343b36bf278e69b42754ecc440",
        "bfb5cf784e9345b569527f58987487814a0f920b2541b4f346840fb5bd82f727",
    ];
    let pictures = check_rows(
        stream,
        &[],
        "137140d104fb49f8344064fa2f72eab4da71e033ce4d120ae98bb466126466bb",
        pixels,
    );
    assert_eq!(
        trace_digest(&pictures[..1], true),
        "181bbf68e3ae46bbcb99a1920f93be75453068cb979e68798060ae1c89ed6707"
    );
    let map = pictures[0].block_map().unwrap();
    assert_eq!(map.units().len(), 56);
    assert_eq!(
        map.at(191, 191).unwrap().rect,
        Rect {
            x: 128,
            y: 128,
            width: 64,
            height: 64
        }
    );
    let frames = assemble(stream);
    assert_eq!(
        frames[0].config().sequence().sps_qtbtt_dual_tree_intra_flag,
        Some(true)
    );
    check_tiled_references(
        stream,
        &pictures,
        168,
        [
            [2241, 930, 930],
            [751, 308, 308],
            [3395, 1233, 1233],
            [938, 302, 302],
        ],
    );
    check_intra_row_tail(stream, 446, [5, 242, 0], [pixels[1], pixels[2], pixels[3]]);
}

// DecoderApp control with cross-tile filtering off. Only the larger
// pictures have tiles. Smaller pictures inherit the change through
// the prediction lists, even on a map-free replay.
fn check_tiled_references(
    stream: &[u8],
    pictures: &[Picture],
    flag: usize,
    changes: [[usize; 3]; 4],
) {
    let frames = assemble(stream);
    let mut isolated = stream.to_vec();
    isolated[flag] ^= 0x80;
    let alternate = without_suffix_sei_from(&isolated, 0);
    let mut control = Decoder::default();
    let mut replay = Decoder::with_block_maps(BUDGET);
    for (i, frame) in frames.iter().enumerate() {
        if i % 2 == 0 {
            let grid = alternate[i].config().picture().grid.as_ref().unwrap();
            assert_eq!(grid.pps_loop_filter_across_tiles_enabled_flag, Some(false));
        } else {
            assert!(alternate[i].config().picture().grid.is_none());
        }
        let local = control.decode(&alternate[i]).unwrap().unwrap();
        assert_eq!(changed_samples(&pictures[i], &local), changes[i]);
        let replayed = if i == 3 {
            let last = replay.decode(frame).unwrap().unwrap();
            assert_eq!(pictures[i].block_map(), last.block_map());
            last
        } else {
            replay.decode_without_block_map(frame).unwrap().unwrap()
        };
        same_picture(&pictures[i], &replayed);
    }
}

const TILE_CC_P: &[u8] = include_bytes!("../vtm-rpr-tile-ccalf-p.vvc");
const TILE_CC_B: &[u8] = include_bytes!("../vtm-rpr-tile-ccalf-b.vvc");

#[test]
fn tile_ccalf_uses_the_selected_aps_before_resampling_for_p_and_b_slices() {
    // VTM 24.0, 144x144 P and 192x192 B with alternating half-sized
    // pictures. CC-ALF uses post-SAO Y even with chroma ALF off.
    for (stream, intra, inter, pixels, flag, changes) in [
        (
            TILE_CC_P,
            "48d081197897168f5e083ea64efaeb31987d3161753f9e7a1d28f7a78c8a9ec2",
            "ae3b8fce58edf9d1d65a62b5af0711ee2805f3c158a69ced69e793f1408b4a40",
            [
                "3914a051e1de149b422a8fa2284c408803208aabeb248b8245a8a628cfdeb253",
                "d4444365dd789be53ecfe85bea34c6e81f8e9d0ed18db12e6c74715cb4b7fbc7",
                "42fb110fa4d9429b4c0d90683d01a5acbd886e2a88a5bf10b9c4bd0e7910e501",
                "6a60c499801c3dfcd6bf5aa0b6a24ba1553bc80203e606edbdd818dc3cd4dc01",
            ],
            126,
            [
                [1503, 49, 72],
                [598, 9, 12],
                [3825, 44, 206],
                [1046, 11, 47],
            ],
        ),
        (
            TILE_CC_B,
            "44243eaff445baf7218be57cf397d879ebaaad2868b2d36124c1ce9acd11e7b4",
            "5bd35d8d9c4457c8700ad00544f5e99a8038c4a1ed2429839bc03da050245bb9",
            [
                "87274104f7bd5dd517e5b62a69be17dfb8dabd6b9b8d5aba146e581ee6241d70",
                "7ffdbd90bc0271776ab23b4f4857aa8cc936c851809f8e19fab507c1c14cd0d4",
                "5a5c2da695580ab063166d924a40e3e5535a2c8c3ce58e813570359d641d4a4f",
                "575044c9f90f8704c8b0524953fda874777787a9f924fc2133bcadc903220a9c",
            ],
            167,
            [
                [2092, 56, 97],
                [885, 11, 24],
                [5976, 55, 345],
                [1675, 18, 55],
            ],
        ),
    ] {
        let pictures = check_rows(stream, &[], inter, pixels);
        assert_eq!(trace_digest(&pictures[..1], true), intra);
        let frames = assemble(stream);
        let sh = |i: usize| &frames[i].slices()[0];
        assert_eq!(sh(0).sh_alf_aps_id_luma, [7]);
        assert_eq!(sh(1).sh_alf_aps_id_luma, [7]);
        assert_eq!(sh(2).sh_alf_aps_id_luma, [6]);
        assert_eq!(sh(2).sh_alf_aps_id_chroma, None);
        assert_eq!(sh(2).sh_alf_cc_cr_aps_id, Some(6));
        assert_eq!(sh(3).sh_alf_enabled_flag, Some(false));
        assert_motion(&pictures[3], (0, 0), 0, 2, [16, 0]);
        check_tiled_references(stream, &pictures, flag, changes);
    }
}

#[test]
fn tiled_intra_rows_keep_their_own_cabac_tail_and_feed_resampled_pictures() {
    // VTM 24.0, four columns of two CTUs. Each 64x64 CU holds four
    // 32x32 luma TUs even though the entire IDR is constant.
    let stream = include_bytes!("../vtm-rpr-tb32-tile-intra.vvc");
    let pixels = [
        "11fa802125fc54a7ed43927a56be3c8845b405d84bd91b8771a5599ad0909119",
        "6eb266f36150f7f37d6099fd2126c1c467d88204fb2502584b7a432269cc885b",
        "fd89884b6b2c610d8da1a572cd9c7459a851b61f6176c173b731161d85c6ac57",
    ];
    let pictures = check_tb32(
        stream,
        &[],
        "b7d227e256b1a505f347b3826728800fe158b5ccf1986c6dec076918fe8954ab",
        "d2abc3ca60409cad170f585f8ab35407c7e3417552f567a55515d11b5d43b6d0",
        pixels,
    );
    assert_eq!(
        assemble(stream)[0].slices()[0]
            .controls
            .sh_entry_point_offset_minus1,
        [3, 2, 3, 2, 3, 2, 3]
    );
    let map = pictures[0].block_map().unwrap();
    assert_eq!(map.units().len(), 8);
    for (i, cu) in map.units().iter().enumerate() {
        assert_eq!(
            cu.rect,
            Rect {
                x: (i as u32 / 2) * 64,
                y: (i as u32 % 2) * 64,
                width: 64,
                height: 64
            }
        );
    }
    check_intra_row_tail(stream, 178, [7, 25, 1], [pixels[1], pixels[2]]);
}

#[test]
fn intra_filtering_uses_the_bound_slice_or_picture_aps() {
    let first = |stream| {
        Decoder::default()
            .decode(&assemble(stream)[0])
            .unwrap()
            .unwrap()
    };
    assert_eq!(
        changed_samples(&first(WPP_ALF_I), &first(WPP_DUAL_I)),
        [19387, 4032, 3744]
    );
    let embedded = assemble(WPP_CC_I);
    let sh = &embedded[0].slices()[0];
    assert_eq!(sh.sh_alf_aps_id_chroma, Some(7));
    assert_eq!(
        (sh.sh_alf_cc_cb_aps_id, sh.sh_alf_cc_cr_aps_id),
        (Some(7), Some(7))
    );
    let separate = assemble(PH_CC_I);
    let ph = separate[0].picture_header();
    assert_eq!(separate[0].slices()[0].sh_alf_enabled_flag, None);
    assert_eq!(ph.ph_alf_aps_id_chroma, None);
    assert_eq!(
        (ph.ph_alf_cc_cb_aps_id, ph.ph_alf_cc_cr_aps_id),
        (Some(7), Some(7))
    );
}

#[test]
fn invalid_intra_row_tail_never_commits_a_reference_even_without_a_map() {
    check_intra_row_tail(
        TILE_IMPLICIT_P,
        350,
        [3, 194, 0],
        [
            "73d33daa4ef6bb7b3622bc69482cdd8353d9ff7ab14e249bd1324e1d568dbbbf",
            "04aea3eaff81266704d14fba0ba495260abf05158e5df2e3d8f2fffafe6d2389",
        ],
    );
    check_intra_row_tail(
        TILE_TB64_P,
        438,
        [2, 274, 0],
        [
            "0b6904e23518ec67d397f044481a7e1909e47f35ff5c4824781757be84de805b",
            "2dfa1798049a06b946f1055179d5313f788a1178f0dee89ebb57c1bb4a06fd69",
        ],
    );
    check_intra_row_tail(
        TILE_CTU32_B,
        399,
        [2, 197, 0],
        [
            "d90d3b5c0b54ea154541a1b3035cc503c8222e8828072e22da78d2dcbfd8371c",
            "a1b9f020ff40699a969b1e1a9df8f9a471670449d6f8b1488749b3413d7b1d26",
        ],
    );
    // The DPH is intact. DecoderApp rejects this last alignment bit
    // after reconstructing the bottom row's partial CTUs.
    check_intra_row_tail(
        WPP_I,
        3188,
        [2, 2862, 2],
        [
            "62ee65e4dd3e4c24058f1a16c3143f3fba2cd5ba10f01ae238a605b5dafcd392",
            "b56db3089d7965fec1583ad7aa37a94d9a54578cfa60d67d7f344e07ec577e1e",
        ],
    );
    check_intra_row_tail(
        WPP_ALF_I,
        3145,
        [2, 2778, 2],
        [
            "71859a84204364bb14ffc22f00eab74cc6a37d304bb93294a328ac81b409400c",
            "1f7808fe4d0b1b6b424da2c4402c89bc77b3114779474490ca9f5210b0e39f67",
        ],
    );
    check_intra_row_tail(
        WPP_DUAL_I,
        3110,
        [2, 2777, 2],
        [
            "2a754b9d9b7732ecfc1acd39358f359312c30f53109b99e62600e267ab345a62",
            "22bdc471043ec96da3f0fb942c630abe2cfdc203ca2ae10b6084db6d538542f4",
        ],
    );
}

fn check_intra_row_tail<const N: usize>(
    stream: &[u8],
    offset: usize,
    location: [usize; 3],
    digests: [&str; N],
) {
    check_intra_alignment(stream, offset, location, "rbsp_alignment_zero_bit", digests);
}

fn check_intra_alignment<const N: usize>(
    stream: &[u8],
    offset: usize,
    [subset, start, row]: [usize; 3],
    expected: &str,
    digests: [&str; N],
) {
    let mut damaged = stream.to_vec();
    damaged[offset] ^= 1;
    let broken = assemble(&damaged);
    let valid = assemble(stream);
    for (mut decoder, observe) in [
        (Decoder::default(), true),
        (Decoder::with_block_maps(BUDGET), true),
        (Decoder::with_block_maps(BUDGET), false),
        (Decoder::with_block_maps(1), true),
    ] {
        let result = if observe {
            decoder.decode(&broken[0])
        } else {
            decoder.decode_without_block_map(&broken[0])
        };
        let Err(DecodeError::Backend(cause)) = result else {
            panic!("expected an invalid CABAC subset");
        };
        assert_eq!(
            cause.to_string(),
            format!(
                "VVC CABAC subset {subset} at slice data RBSP byte {start}, local CTU row {row}"
            )
        );
        assert!(matches!(
            cause.source().unwrap().downcast_ref::<DecodeError>(),
            Some(DecodeError::Syntax(
                codec_vvc::VvcCodecError::InvalidField {
                    field,
                    value: 1,
                }
            )) if *field == expected
        ));
        assert!(matches!(
            decoder.decode(&broken[1]),
            Err(DecodeError::MissingReference)
        ));
        decoder
            .decode_without_block_map(&valid[0])
            .unwrap()
            .unwrap();
        assert_eq!(valid.len(), digests.len() + 1);
        for (frame, digest) in valid[1..].iter().zip(digests) {
            assert_eq!(
                native_sha256(&decoder.decode(frame).unwrap().unwrap()),
                digest
            );
        }
    }
}

// VTM 24.0 low-delay P and B, CTUSize=64, 10-bit 4:2:0, WPP,
// SAO, ALF and CCALF. A moving checkerboard with chroma derived
// from luma differences. SwitchPocPeriod=1 with a 2x ratio on
// both axes. POC 2 has only the filtered POC 1 in its active lists.
const RPR_CC_P: &[u8] = include_bytes!("../vtm-rpr-wpp-ccalf-p.vvc");
const RPR_CC_B: &[u8] = include_bytes!("../vtm-rpr-wpp-ccalf-b.vvc");

#[test]
fn resampled_wpp_rows_use_fixed_filters_then_both_cross_component_aps() {
    // VTM 24.0, 144x144 → 72x72 → 144x144. The first P picture
    // selects fixed filters. POC 2 uses three tile columns and CC-ALF.
    let stream = include_bytes!("../vtm-rpr-wpp-alf-tiles.vvc");
    let pictures = check_rows(
        stream,
        &[158],
        "4a01448e54025b053edd69b9326a453f37275e3898b1268a4b47aabf189fe7f3",
        [
            "26bde4679a3c81b8f20025ec7024985447089f67cb2730dcfbee2ea274d0f519",
            "8d54d42418feee25e57afc9cdf970908129506f01a507e76b687f66d87f1c8f8",
            "3249c9344f732d4ae483106c8b6121eb6f1369d6e764629ce8f23ced3f257093",
        ],
    );
    assert_eq!(
        trace_digest(&pictures[..1], true),
        "d31f58fdb94b7541d714be8b20ae31b890ac32f8261c38121ef4c7fed375e2ad"
    );
    let frames = assemble(stream);
    let fixed = &frames[1].slices()[0];
    assert_eq!(fixed.sh_alf_enabled_flag, Some(true));
    assert!(fixed.sh_alf_aps_id_luma.is_empty());
    let sh = &frames[2].slices()[0];
    assert_eq!(
        (sh.sh_alf_cc_cb_aps_id, sh.sh_alf_cc_cr_aps_id),
        (Some(7), Some(7))
    );
    assert_eq!(
        sh.controls.sh_entry_point_offset_minus1,
        [407, 389, 102, 442, 420, 101, 111, 87]
    );
    let last = replay_last_with_map(&frames, &pictures);
    assert_motion(&last, (0, 0), 0, 1, [32, 0]);
}

#[test]
fn resampled_rows_keep_alf_and_cross_component_filters_in_the_reference_picture() {
    for (stream, offsets, trace, pixels) in [
        (
            RPR_CC_P,
            &[204][..],
            "80fd590aee2269c9e6170d32eb119bdb346476d7afdf40be06160b7e568c0401",
            [
                "c837be7ef5437f74ee27d348bf0278b69e868cf2483578ad4f5d793828a32954",
                "b0c20f9b358515058b28d1c6cac60563c79a46ae15c8331b5a319065db2e2ddc",
                "b866979e718ed0c074515be46e51e6db2c77c222e2a00d665aca744f26d7183d",
            ],
        ),
        (
            RPR_CC_B,
            &[],
            "20daa1cd79f335847a7d1ea1b6adb82ac333c254df38f250955c643dd7337500",
            [
                "0cb10683878cfa230dd1fc162c3531487aacc05f1678396abd721e835a8593b6",
                "36c1eaa879106afa57d1dd6ebffd7eeb5a84a3c95d24e380c19bcb8f483b4571",
                "b3e78603fe86c44952f8e90bff1cd7bec4360644c945301c6a8c88186eebc1d7",
            ],
        ),
    ] {
        let pictures = check_rows(stream, offsets, trace, pixels);
        let frames = assemble(stream);
        let last = replay_last_with_map(&frames, &pictures);
        assert_motion(&last, (0, 0), 0, 1, [32, 0]);
        let sh = &frames[2].slices()[0];
        assert_eq!(sh.sh_alf_cc_cr_aps_id, Some(6));
        if stream == RPR_CC_P {
            // Cr uses APS 7 in the downscaled picture. In POC 2 both
            // CC filters switch to APS 6 while chroma ALF still uses 7.
            assert_eq!(frames[1].slices()[0].sh_alf_cc_cr_aps_id, Some(7));
            assert_eq!(sh.sh_alf_cc_cb_aps_id, Some(6));
            assert_eq!(sh.sh_alf_aps_id_chroma, Some(7));
        }
    }
}

fn replay_last_with_map(frames: &[VvcAccessUnit], pictures: &[Picture]) -> Picture {
    let mut replay = Decoder::with_block_maps(BUDGET);
    for (i, frame) in frames[..2].iter().enumerate() {
        let bare = replay.decode_without_block_map(frame).unwrap().unwrap();
        assert_eq!(bare.block_map(), Err(BlockMapError::Disabled));
        same_picture(&pictures[i], &bare);
    }
    let last = replay.decode(&frames[2]).unwrap().unwrap();
    same_picture(&pictures[2], &last);
    assert_eq!(last.block_map(), pictures[2].block_map());
    last
}

// VTM 24.0 low-delay, 144x144 with partial CTUs at the right and
// bottom, WaveFrontSynchro=1. P: explicit row lengths, SAO and ALF
// in PH. B: implicit lengths, TMVP and ALF in SH with collocated L1.
const WPP_CC_P: &[u8] = include_bytes!("../vtm-wpp-ccalf-p.vvc");
const WPP_CC_B: &[u8] = include_bytes!("../vtm-wpp-ccalf-b.vvc");

#[test]
fn native_wavefront_preserves_monochrome_and_high_chroma_predictions() {
    // VTM 24.0, synthetic 192x136 low-delay P and 192x160 random access.
    // Exercise monochrome 12-bit, 4:2:2 12-bit with bi-prediction and GPM,
    // and 4:4:4 10-bit. Check VTM's row entries, motion grids and planar output.
    check_rows(
        include_bytes!("../vtm-wpp-mono12-p.vvc"),
        &[11],
        "ece415a7279d394e99578c2043c6a0bd327ed5eb83857e77286beac967765ada",
        [
            "5a9956b48b4435e7f796c35d67ff9d77fd6efbc21b83192c3a57db78b6fafa8a",
            "c67e64cae599a0d31022493001dba6308b7c9c1d6cd6c049cd8f8e75fe162ef1",
        ],
    );
    check_rows(
        include_bytes!("../vtm-wpp-422-b.vvc"),
        &[344],
        "3198e2d355b4502fd71348315e7115c6caf138a4ddcfa4f07024af2ef6d95ee1",
        [
            "c86974b4b74fb27f43fef901e026c2faed462a7209d68ff49b977c4bc1c7356d",
            "b3c1a8e178286dabbd97221c4cb353f5d737045957ff82a22dbab52977d15d55",
            "dedae2ac3bb6236c5aa913f0398c0524881ee0558ae7e282ace1bc42114e5d6c",
            "13883fbe9cd6d444154e969ab0932849b895079e3166fc3caaa8780e17b9ccf0",
        ],
    );
    check_rows(
        include_bytes!("../vtm-wpp-444-p.vvc"),
        &[8],
        "3b7c61374d03e581a60fd7c2e87d5c377e9a2a496d88009bf014a585563d8afe",
        [
            "4b774f8a58dea5b5d30c563c9a5e8935c8165d4efe87a77ab198c89c8f6d0407",
            "131536cbece3312a5d20db1aa060e26414e5acd32b3118f0024536ea51cd18f0",
        ],
    );
}

#[test]
fn native_wavefront_keeps_aps_and_motion_when_only_the_last_picture_is_observed() {
    let p = check_rows(
        WPP_CC_P,
        &[283, 221],
        "4cb8028312b311f67948977653f1cf6684319e2dd3c3d601714f175ce7b1acc3",
        [
            "3edb3efab36fe87fda89ccd4ddd88393ed933573a2fe82fea543e874c76474fb",
            "2dff6809ed1a8f9005d455f46bf1f2702c41fabf572ea13b5182e4f3a608667c",
            "3145f41e6578783391ffbcca409a72bfeb8c24607bb854f52d652d854c74a0af",
        ],
    );
    let frames = assemble(WPP_CC_P);
    let ph = frames[1].picture_header();
    assert_eq!(frames[1].slices()[0].sh_alf_enabled_flag, None);
    assert_eq!(
        (ph.ph_alf_cc_cb_aps_id, ph.ph_alf_cc_cr_aps_id),
        (Some(7), Some(7))
    );
    let last = replay_last_with_map(&frames, &p);
    assert_motion(&last, (0, 0), 0, 1, [32, 0]);
    assert_motion(&last, (80, 0), 1, 0, [-368, 576]);

    let b = check_rows(
        WPP_CC_B,
        &[],
        "9aa22c2d28518adaa4ccbd3f1cecfe0626a08db747b1502a14022e88d65ddb7b",
        [
            "0cb10683878cfa230dd1fc162c3531487aacc05f1678396abd721e835a8593b6",
            "9ec953738b684376c6a673e4b967d7a5ebdeef5b5e03c1eb6c62399773558c9d",
            "c185885f53c1298f42f85c792f363befc6e61a9ac5bd1219fd0373482433c60f",
        ],
    );
    let frames = assemble(WPP_CC_B);
    assert_eq!(frames[1].slices()[0].sh_alf_cc_cr_aps_id, Some(7));
    assert_eq!(frames[2].slices()[0].sh_alf_cc_cb_aps_id, Some(6));
    let last = replay_last_with_map(&frames, &b);
    assert_motion(&last, (76, 0), 1, 0, [-64, 576]);
    let mv = Translation {
        ref_idx: 0,
        reference: VvcReferenceSource::Picture { id: (), poc: 1 },
        dx_16: 32,
        dy_16: 0,
    };
    assert_eq!(
        last.block_map().unwrap().at(0, 0).unwrap().motion,
        InterMotion::Translational([Some(mv); 2])
    );
}

// VTM 24.0, CTUSize=32, Log2MaxTbSize=5. The B stream (88x80)
// has implicit entry lengths and collocated L1. The P stream
// switches between 80x80 and 40x40 with explicit entries.
const WPP_B32: &[u8] = include_bytes!("../vtm-wpp-ctu32-b.vvc");
const WPP_RPR_P32: &[u8] = include_bytes!("../vtm-rpr-wpp-ctu32-p.vvc");

#[test]
fn native_and_resampled_rows_infer_the_transform_limit_at_ctu_size_32() {
    for (stream, offsets, trace, pixels) in [
        (
            WPP_B32,
            &[][..],
            "fc81296f9948f36d3a7f08eba4863ab8f3eafe5e550961676f87fa8e94d4e23c",
            [
                "badfc975f6e877b3f16d4a9cf45cb5eda773b0b363224c753842705ffab20e48",
                "5181e481a674c55f9ad93f623bf71afd316f20f4686c3196bc5f9abdab70053a",
                "9462216ee7d9b725f129067d21349416984ca662b9854e74080065fc1a5bbc1e",
            ],
        ),
        (
            WPP_RPR_P32,
            &[52],
            "05ac599c43322aca56cd900f946690eff5f4507c7c08fa3b3cd701c1c5a99320",
            [
                "a7f9663c83c37c185d4fa35034256b7c9514a6123a9f3f38636efb444a4c724e",
                "1a46578af3807b0a68d47e15a03a354e087f14c9e77b14ad7f3c62bca35e6b29",
                "b11e47b66572d44eab678093e8ca3c4fdff408da2fa9aff25ff197ae27d75439",
            ],
        ),
    ] {
        let frames = assemble(stream);
        let seq = frames[0].config().sequence();
        assert_eq!(seq.prefix.sps_log2_ctu_size_minus5, 0);
        assert_eq!(seq.sps_max_luma_transform_size_64_flag, None);
        let pictures = check_rows(stream, offsets, trace, pixels);
        let last = replay_last_with_map(&frames, &pictures);
        assert_eq!(last.block_map().unwrap().ctu_size, 32);
        if stream == WPP_RPR_P32 {
            assert_motion(&last, (0, 0), 0, 1, [32, 0]);
        }
    }
}

// VTM 24.0, CTUSize=64, WaveFrontSynchro=0. All rows share
// a single CABAC engine and one set of filter decisions.
const ROW_FILTERS_P: &[u8] = include_bytes!("../vtm-row-filters-p.vvc");
const ROW_ALF_B: &[u8] = include_bytes!("../vtm-row-alf-b.vvc");
const ROW_GEO_B: &[u8] = include_bytes!("../vtm-row-geo-b.vvc");

#[test]
fn continuous_rows_keep_native_prediction_with_picture_and_slice_filters() {
    let p = check_rows(
        ROW_FILTERS_P,
        &[],
        "5f6185a78e012d4cdf8881ab2575358d737ea28ee10115c2f136ec3fccd47a15",
        [
            "0074398db3bc9176a90dab5fc67e6fc0ad87a07a21b74f1df120590e206067f6",
            "d19ad99060e04e19b8da1b929829520fbf93b8e7dbf2979c2190fa62fb4f95d2",
            "89b1a4b499b23ab108689a4d606bb566c2014c9616d72198d3bf3e98cddf56d5",
        ],
    );
    let frames = assemble(ROW_FILTERS_P);
    let ph = frames[1].picture_header();
    assert_eq!(ph.ph_sao_luma_enabled_flag, Some(true));
    assert_eq!(
        (ph.ph_alf_cc_cb_aps_id, ph.ph_alf_cc_cr_aps_id),
        (Some(7), Some(7))
    );
    let last = replay_last_with_map(&frames, &p);
    assert_motion(&last, (0, 0), 0, 1, [32, 0]);

    // SAO is off in the SPS. CCALF changes components and APS IDs.
    let b = check_rows(
        ROW_ALF_B,
        &[],
        "aa2218250f427f518b820c531f04df1a2c253fbfd9d4269eb4801e8e0e7fbc45",
        [
            "c2c5d63a6065d19185b9ec3420d4115f95319430e9752f9f9d58b259c5fda554",
            "e5c3798c35c5a00eb4ffca60074583f257952938b1a4947903dadd60a943cc29",
            "a8e4fae2451767f2356c95e95e254a733b2457753361820f0265ef2e495e48fb",
        ],
    );
    let frames = assemble(ROW_ALF_B);
    assert!(!frames[0].config().sequence().sps_sao_enabled_flag);
    assert_eq!(frames[1].slices()[0].sh_alf_cc_cr_aps_id, Some(7));
    assert_eq!(frames[2].slices()[0].sh_alf_cc_cb_aps_id, Some(6));
    replay_last_with_map(&frames, &b);
}

#[test]
fn continuous_rows_do_not_collapse_geometric_motion_into_a_single_translation() {
    let pictures = check_rows(
        ROW_GEO_B,
        &[],
        "8a06e74a93c64a53ad1869b624191391f4597e4acf2efbdbb340fe3b2c988f4d",
        [
            "91b6394e510a7f334215c31b394583fb9254cc25f399ef06c25d7f3df12654b6",
            "bff050f62ded68fd7d462ccfc82a9a361b91408853b750104d1e6ff699f9715f",
            "c6931930661fcf66feaab5aebb7b25d1f717bbf0c9dea8bdef1a54a72c3d0a2b",
        ],
    );
    let frames = assemble(ROW_GEO_B);
    let seq = frames[0].config().sequence();
    assert!(seq.sps_dmvr_enabled_flag && seq.sps_bdof_enabled_flag);
    assert_eq!(frames[2].slices()[0].sh_alf_enabled_flag, Some(false));
    assert_eq!(
        frames[2].slices()[0].controls.sh_sao_luma_used_flag,
        Some(true)
    );
    replay_last_with_map(&frames, &pictures);
    // VTM reports six GeoPartitioning records. Within this 8x8 leaf
    // MotionBufL0 is (-128, 0) above and (-144, 48) below.
    let map = pictures[1].block_map().unwrap();
    assert_eq!(
        map.units()
            .iter()
            .filter(|cu| cu.motion == InterMotion::Geometric)
            .count(),
        6
    );
    assert_eq!(map.at(72, 40).unwrap().motion, InterMotion::Geometric);
}

// VTM 24.0 random access, AMaxBT=1. A 96x96 embedded PH stream
// with explicit row lengths and 128x96 separate PHs with implicit
// lengths. Hash the native planes in decoding order for both.
const PARTITION_EMBEDDED: &[u8] = include_bytes!("../vtm-wpp-partition-embedded.vvc");
const PARTITION_PH: &[u8] = include_bytes!("../vtm-wpp-partition-ph.vvc");

#[test]
fn picture_partition_overrides_are_local_to_the_signalled_wavefront_picture() {
    for (stream, pocs, trace, pixels) in [
        (
            PARTITION_EMBEDDED,
            &[0, 4, 2, 1, 3][..],
            "332233c0bd94dcffd1e4097a47e64061326023f028332d2cd55bab479be717ba",
            "9d9aacd8401e12ebac4873384537b5d0578f2ab2510766cd09b622869db8ba68",
        ),
        (
            PARTITION_PH,
            &[0, 8, 4, 2, 1, 3, 6, 5, 7],
            "f9dbfc7b0343cb14ba7545b3d86c7db6c5e1cd4ff616a1c6a531e831f9134457",
            "d2515f6a0bf48d87f98b31ecc2ef9e2400376a2530dab6d4fa2f31413cf21a45",
        ),
    ] {
        let frames = assemble(stream);
        let pictures = alongside(stream, BUDGET);
        assert!(pictures.iter().map(Picture::poc).eq(pocs.iter().copied()));
        assert_eq!(trace_digest(&pictures[1..], true), trace);
        let mut hash = Sha256::new();
        let mut replay = Decoder::with_block_maps(BUDGET);
        for (au, picture) in frames.iter().zip(&pictures) {
            let ph = au.picture_header();
            let overridden = matches!(picture.poc(), 3 | 5 | 7);
            assert_eq!(
                au.slices()[0].picture_header.is_some(),
                stream == PARTITION_EMBEDDED
            );
            assert_eq!(ph.ph_partition_constraints_override_flag, Some(overridden));
            assert_eq!(
                ph.ph_log2_diff_max_bt_min_qt_inter_slice,
                overridden.then_some(2)
            );
            assert_eq!(
                au.config()
                    .sequence()
                    .sps_log2_diff_max_bt_min_qt_inter_slice,
                Some(3)
            );
            let actual = if overridden {
                let result = replay.decode(au).unwrap().unwrap();
                assert_eq!(result.block_map(), picture.block_map());
                result
            } else {
                replay.decode_without_block_map(au).unwrap().unwrap()
            };
            same_picture(picture, &actual);
            assert!(picture.hash_checks().eq([HashCheck::Compared {
                method: HashMethod::Md5,
                y: true,
                chroma: Some([true, true])
            }]));
            for plane in 0..3 {
                for sample in picture.rows(plane).flatten() {
                    hash.update(sample.to_le_bytes());
                }
            }
        }
        assert_eq!(format!("{:x}", hash.finalize()), pixels);
        assert_motion(
            &pictures[if stream == PARTITION_PH { 5 } else { 4 }],
            (0, 0),
            1,
            0,
            [144, -48],
        );
    }
}

// VTM 24.0 AdaptiveQP=1, MaxQPAdaptationRange=8 on a moving 9x9
// checkerboard next to low-texture strips. The 136x144 B stream
// uses implicit WPP boundaries, a separate PH and dual intra trees.
// The 80x80 P stream switches to 40x40 and back with explicit lengths.
// The 160x128 B stream uses an embedded PH and no row synchronization.
const WPP_QG_B: &[u8] = include_bytes!("../vtm-wpp-qg-b.vvc");
const WPP_QG_RPR: &[u8] = include_bytes!("../vtm-wpp-qg-rpr.vvc");
const ROW_QG_B: &[u8] = include_bytes!("../vtm-row-qg-b.vvc");

#[test]
fn wavefront_quantization_groups_follow_luma_order_and_the_previous_row() {
    let pictures = check_rows(
        WPP_QG_B,
        &[],
        "0d2937e4e437872649139fe630d2c24eaca2ef117945b9fca2f41d9d31f9b7db",
        [
            "cf140d5c3fd49c6f54b6be5334ed1f2cfa6d67bcd87323dd1e8ab51e9796a7d2",
            "8ad2800479dfb0d030ec84b79a1d0235270cfc4b85705dde2dc28aca73eb688b",
            "3a68097affa931017ce0263324766b0dbc6c8c262555997e7b46646a097ba14b",
        ],
    );
    assert_eq!(
        trace_digest(&pictures[..1], true),
        "c1166a7a172c63e0e4705344cfc37defca7895ebbebef7999a64c3faf549b73d"
    );
    let frames = assemble(WPP_QG_B);
    assert_eq!(
        frames[0].picture_header().ph_cu_qp_delta_subdiv_intra_slice,
        Some(2)
    );
    assert_eq!(
        frames[1].picture_header().ph_cu_qp_delta_subdiv_inter_slice,
        Some(2)
    );
    let map = pictures[1].block_map().unwrap();
    // The 32x32 group starts with skips, then changes from 40 to 32
    // at its first residual. Later skips in the same group retain 32.
    for (x, y, skip, qp) in [
        (32, 0, true, 40),
        (32, 16, false, 32),
        (52, 16, true, 32),
        (0, 32, true, 36),
        (64, 0, true, 42),
        // Row one predicts from (0,63), not the last QP of row zero.
        (0, 64, true, 36),
        (0, 128, true, 36),
    ] {
        let cu = map.at(x, y).unwrap();
        assert_eq!((cu.skip, cu.slice_qp_y, cu.qp_y), (skip, 40, qp));
    }
    replay_last_with_map(&frames, &pictures);
}

#[test]
fn quantization_groups_survive_resolution_changes_and_continuous_rows() {
    let scaled = check_rows(
        WPP_QG_RPR,
        &[60],
        "63f7bb253b3ceb698a77fe0304d1dbb32efa29d46de331df9f214baf911e54e6",
        [
            "1355bec2cb703b7ebe95c21924da8cb6fb2a4ca4ff8536377b93df5656ff80a1",
            "01090660993b742f937a1463a3c3a2d17bbc1e27ca25699f8e9a5219c4a1ff99",
            "959511a1637ab31810421089b4aaddd784c923456670bf840efb7c2556fba722",
        ],
    );
    assert_eq!(
        trace_digest(&scaled[..1], true),
        "d00cf47e7c7a298e692b39da6543595bd0afc0868818d4fde6883f81175136be"
    );
    let last = replay_last_with_map(&assemble(WPP_QG_RPR), &scaled);
    let map = last.block_map().unwrap();
    assert_eq!(map.ctu_size, 32);
    assert_eq!(map.at(0, 0).unwrap().qp_y, 28);
    assert_eq!(map.at(32, 16).unwrap().qp_y, 40);
    assert_motion(&last, (0, 0), 0, 1, [-128, 0]);

    let continuous = check_rows(
        ROW_QG_B,
        &[],
        "b0006baee5e0adc6c5ba1cf1afb00ec1896e7f7c7d1f435eb204e8b659f05a51",
        [
            "2daa3334720f010d679473f43d927f15cd3a391d5b97090a943b1861ead8cb8f",
            "96c18882bdb4a774303520c7449bd571583222b31c9b8395d158a458c51be81c",
            "010fa630f4cc9e91b84a16e57c101acb73859a7bc54ab74c1a9af8c4777577c3",
        ],
    );
    assert_eq!(
        trace_digest(&continuous[..1], true),
        "0ce4f88598b3322af87c0cfc1af75c80b20119ffe8655dfa4280be4e931cfb03"
    );
    let frames = assemble(ROW_QG_B);
    assert_eq!(
        frames[1].picture_header().ph_cu_qp_delta_subdiv_inter_slice,
        Some(3)
    );
    replay_last_with_map(&frames, &continuous);
}

// VTM 24.0, 10-bit 4:2:0. Decoded chroma gradients and luma edges
// exercise both Cb/Cr adjustments and joint CbCr residuals. The B
// streams use global dual intra trees and different component limits.
const WPP_CHROMA_B: &[u8] = include_bytes!("../vtm-wpp-chroma-b.vvc");
const WPP_CHROMA_RPR: &[u8] = include_bytes!("../vtm-wpp-chroma-rpr.vvc");
const ROW_CHROMA_B: &[u8] = include_bytes!("../vtm-row-chroma-b.vvc");

#[test]
fn wavefront_uses_all_six_chroma_entries_independently_of_luma_groups() {
    // VTM ChromaQPAdj and ChromaQPAdj_Chroma report all six
    // choices, including the last index in sixteen chroma CUs.
    let pictures = check_rows(
        WPP_CHROMA_B,
        &[],
        "f3405ff6655185b54767539332b5eb7a106c3afe39563127fd9585d63ecb5830",
        [
            "364688bad9aee26c541599bb7fbfa9ebc9f67ada8293fab98b5f5164cbdc727d",
            "e9d8055f98912e1ef3728ff5e938193efbb0b6cc20d1f4c73ccaf240eddb93af",
            "bdb4baa0253943563d1c244e98a1f70e6efd7a1ab684b899412f0b71de25ed50",
        ],
    );
    assert_eq!(
        trace_digest(&pictures[..1], true),
        "289ad2f44eff6d0f09102d4eae5ca1398fde6ce6277566bcb276816a389068f5"
    );
    let frames = assemble(WPP_CHROMA_B);
    let pps = frames[0].config().picture();
    assert_eq!(pps.pps_cb_qp_offset_list, [2, -3, 4, -5, 6, -7]);
    assert_eq!(pps.pps_cr_qp_offset_list, [-1, 2, -3, 4, -5, 6]);
    assert_eq!(pps.pps_joint_cbcr_qp_offset_list, [2, -2, 4, -4, 6, -6]);
    let ph = frames[1].picture_header();
    assert_eq!(ph.ph_cu_qp_delta_subdiv_inter_slice, Some(0));
    assert_eq!(ph.ph_cu_chroma_qp_offset_subdiv_inter_slice, Some(4));
    replay_last_with_map(&frames, &pictures);
}

#[test]
fn continuous_rows_apply_chroma_offsets_without_luma_deltas() {
    let pictures = check_rows(
        ROW_CHROMA_B,
        &[],
        "26709c0de1ac9eeda725f27e41dfae52fb39ebe4008e34188586005acd1b9c57",
        [
            "356bbcd6a6cbca8016765e6223cd030538aacc7649449e0f4b1a02176f1bdd16",
            "68f4f53bc1dd7a6a7730f7066131a344a740f6c333cc152c7b1669a606667ec4",
            "26a27758f2082b0a53b7cb5f803ab2b756a293f75138a1f24a2b2ea565da4a2b",
        ],
    );
    assert_eq!(
        trace_digest(&pictures[..1], true),
        "f0b2e693e2304648af4140c9d9b4ab6b3e9b752abe21108e5fbae36499b618b7"
    );
    let frames = assemble(ROW_CHROMA_B);
    for (au, picture) in frames.iter().zip(&pictures) {
        assert!(!au.config().picture().pps_cu_qp_delta_enabled_flag);
        assert_eq!(
            au.slices()[0].controls.sh_cu_chroma_qp_offset_enabled_flag,
            Some(true)
        );
        assert!(
            picture
                .block_map()
                .unwrap()
                .units()
                .iter()
                .all(|cu| cu.qp_y == cu.slice_qp_y)
        );
    }
    replay_last_with_map(&frames, &pictures);
}

#[test]
fn chroma_group_limits_follow_the_active_resampled_picture() {
    let pictures = check_rows(
        WPP_CHROMA_RPR,
        &[48],
        "72e1ac7745c6a8528bb716e1e96ce3d16a9d392de8802fbdce456bdcd2a19dfd",
        [
            "9814a39d8943bd592703309aeca4c9f2ed9f732cc435399f9a200affadfeb231",
            "605ea577cd95795041af4b1ccb2759d387e98cba8a36000764524039f3c82086",
            "dc0231c6d86920dcc24dc00816254dbe431d161983e09b42597d0852a1076f9b",
        ],
    );
    assert_eq!(
        trace_digest(&pictures[..1], true),
        "5f887a2cf70dfe2b9d9b941d637c5b60a8bcca3c71231e88ffe29091f20ad925"
    );
    let frames = assemble(WPP_CHROMA_RPR);
    assert!(
        frames[1]
            .config()
            .picture()
            .pps_joint_cbcr_qp_offset_list
            .is_empty()
    );
    replay_last_with_map(&frames, &pictures);
    // VTM also verifies POC 1 at depth 1. The 40x40 middle picture
    // has no additional offset decision at depth 2.
    let changed = flip_row_control(
        WPP_CHROMA_RPR,
        1,
        "rbsp.ph_cu_chroma_qp_offset_subdiv_inter_slice",
        21..24,
    );
    assert_eq!(
        assemble(&changed)[1]
            .picture_header()
            .ph_cu_chroma_qp_offset_subdiv_inter_slice,
        Some(1)
    );
    for (a, b) in alongside(&changed, BUDGET).iter().zip(&pictures) {
        same_picture(a, b);
        assert_eq!(a.block_map(), b.block_map());
    }
}

// VTM 24.0 low-delay, synthetic moving gradients. Log2MaxTbSize=5,
// single or dual tree. The digest counts original luma CUs, including
// those with no coded Y, and never the transform partitions.
fn check_tb32(
    stream: &[u8],
    offsets: &[u32],
    intra: &str,
    inter: &str,
    pixels: [&str; 3],
) -> Vec<Picture> {
    let frames = assemble(stream);
    let seq = frames[0].config().sequence();
    assert_eq!(seq.sps_max_luma_transform_size_64_flag, Some(false));
    let pictures = check_rows(stream, offsets, inter, pixels);
    assert_eq!(trace_digest(&pictures[..1], true), intra);
    replay_last_with_map(&frames, &pictures);
    pictures
}

#[test]
fn transform_splits_preserve_intra_modes_and_inter_motion_across_wavefront_rows() {
    // 144x144 CTU64, checkerboard in the bottom right. MIP at
    // (0,0), ISP, adaptive QP and four SBT splits on smaller CUs.
    let p = check_tb32(
        include_bytes!("../vtm-wpp-tb32-p.vvc"),
        &[39, 126],
        "2b222e35c6a2d54d03dc7b0b31568edcf23baa95631f1a5bb5973150f3784f7e",
        "4d85d76922af44f80d70df1601382f7fc93cc6dcbb54c7b84f22888971d5552b",
        [
            "8b2925cf24a564c97b8d44f520c15daac557b01d3224db3c496d17791f5bab84",
            "2cbce3351501d779a7af524e3514abd1e9528a6eca79ef260b726cd9f0ceb13e",
            "e89db0a920ff36529a90fe2c297f78ac95208a87120ec9acddd3e0e6de62e388",
        ],
    );
    let mip = p[0].block_map().unwrap().at(63, 63).unwrap();
    assert_eq!(mip.mode, Mode::Intra);
    assert_eq!(mip.intra_mode, None);
    assert_eq!((mip.rect.width, mip.rect.height), (64, 64));
    // 160x152 CTU128, implicit row lengths, MaxTsSize=16. VTM
    // records both zero and nonzero luma CBFs in this 16-TU CU.
    let b = check_tb32(
        include_bytes!("../vtm-wpp-tb32-b.vvc"),
        &[],
        "985fd3f2a1931c9169f3a5e548dbdb8261b906a80348526959ebd7315d659513",
        "c0cbef78e747c762f58f7274a7c3132ae0f52e1e20b1f2b19e6d21d456b6b58d",
        [
            "5ff91888aef90c86a8782376de74b88c48f7dc0344ac83357dfa71413b13840e",
            "f96edd443215f717535bf165f2f9aa74127162628d16188bf81df2e4f49d1dbb",
            "62778b413b164932e73af3a79f3f03afe919bbc5f7ad03a0a29dd5ed1d1a535a",
        ],
    );
    let large = b[1].block_map().unwrap().at(127, 127).unwrap();
    assert_eq!(large.mode, Mode::Inter);
    assert!(!large.skip);
    assert_eq!((large.rect.width, large.rect.height), (128, 128));
}

#[test]
fn wavefront_bdpcm_keeps_single_tree_transforms_and_motion_in_both_rows() {
    // VTM 24.0, MaxTbSizeY=MaxTsSize=32, repeated luma bars and
    // chroma impulses. POC 0 uses vertical BDPCM on both left
    // chroma CUs. POC 2 uses it on Y, Cb and Cr at (96,8).
    let p = include_bytes!("../vtm-wpp-tb32-bdpcm-p.vvc").as_slice();
    let p_pixels = [
        "c380c3fd96a12860495f904452fa65851664467bc5a86c313aa44dd0b0c47cab",
        "cdc52135b0e2bfa335f21c53dcdba9d91078f0b6c326b8c3bf61c513ac1fdb5e",
        "225d513aeb2345027adcada7a61088d52028bbc742c962cb4fe77695938e9cf0",
    ];
    let pics = check_tb32(
        p,
        &[3],
        "c95c67fc07d01dc8c4bfda1ecd7b357bad47e80e07d433dcb6535d0a8dff9360",
        "6d4deb4a83bd0fa380bfd29da868b1bd6aaa5d7cc50b5c2f53780be71e04fdc2",
        p_pixels,
    );
    assert_motion(&pics[1], (0, 0), 0, 0, [-32, 0]);
    let intra = pics[2].block_map().unwrap().at(96, 8).unwrap();
    assert_eq!(
        (intra.mode, intra.intra_mode, intra.qp_y),
        (Mode::Intra, Some(50), 27)
    );

    // 264x136, CTU128. Both chroma blocks at luma (128,64) and
    // (192,64) use BDPCM. Ignoring their flags changes 72 samples
    // in each chroma plane. The first B uses a 128x128 bi-predicted CU.
    let b = include_bytes!("../vtm-wpp-tb32-bdpcm-b.vvc").as_slice();
    let b_pixels = [
        "b7a8e874c370b23a638e454747f2d2c7763eba7a466d9f3bba99ee8d90ff2802",
        "8fefe632099868fa6868dc1536ae86de5aa12feccbb58ed5babec9bd09465c92",
        "87b1ca839090015fc60be18c1c072ba0bb720db2e1f00077cbb6732b5a90da0e",
    ];
    let pics = check_tb32(
        b,
        &[27],
        "28f2b2ab89fb95f1042fd9fe20aef6ebdb8d3cb3b9af5bab154e1b445cb3c281",
        "42ade7ba4c8710234e53ffc706ff9abf9d2fd0ece860a550a5ec24a5b04d48da",
        b_pixels,
    );
    let first = pics[1].block_map().unwrap().at(0, 0).unwrap();
    assert_eq!((first.rect.width, first.rect.height), (128, 128));
    assert_eq!(
        first.motion,
        InterMotion::Translational([Some(coded(0, 0, 0, 0)); 2])
    );

    // DecoderApp rejects both kinds of padding before the IDR can
    // become a reference. All VCL lengths and DPH values stay intact.
    for (stream, [row_end, slice_end, next], [_, a, b]) in [
        (p, [177, 189, 30], p_pixels),
        (b, [509, 555, 318], b_pixels),
    ] {
        check_intra_alignment(
            stream,
            row_end,
            [0, 0, 0],
            "byte_alignment_bit_equal_to_zero",
            [a, b],
        );
        check_intra_row_tail(stream, slice_end, [1, next, 1], [a, b]);
    }
}

#[test]
fn transform_splits_follow_resampled_and_single_row_pictures() {
    // 144x144 → 72x72 → 144x144. The P slice also uses SBT at (32,32).
    let scaled = check_tb32(
        include_bytes!("../vtm-wpp-tb32-rpr.vvc"),
        &[70],
        "ac90f0d40d67f99379fa4fb2cc980e0dbb7ae69e07a2f8f255254309d3ea5e0c",
        "1b11dc9a2a3f9483e8f6f95934c5ac2f8254d1b7ff66a766c9aa3617982c9dc8",
        [
            "97d56446da9cf212defca39dc333cf079fd05be448d0970df2aa932a85c4a117",
            "aae2d598c00dc46268f5ad6558051c1227d8dbf49cb388846e6183c1142bb31e",
            "bd19836fbf80b03fc792d197242357076cf93b541b209212d072f6193c4cdbc5",
        ],
    );
    assert_eq!(scaled[1].size(), (72, 72));
    assert_eq!(scaled[2].size(), (144, 144));
    // 144x64, WPP signalled but no row transition or ALF.
    let single = check_tb32(
        include_bytes!("../vtm-row-tb32-b.vvc"),
        &[],
        "055e6252207987e2487ff13c5a49fe6a783eea0b587dfc3c57262191376bde08",
        "2d61fc51af68dd97e509cc899bf1364e877dd31f0f1719a66216a64e712815fc",
        [
            "9efc28814fc71c14b426f65e0aa25e30264dd328f3eb47cb746ef8140595e014",
            "79d1d6666e421ce9a44fb5eccd245b1b3e98e74ea7e37b467ffadf032d14cb9b",
            "aa28a34609688d3738c33a89bfbd726f5811970f7fafb7c6187a54228997a772",
        ],
    );
    assert_eq!(
        single[1]
            .block_map()
            .unwrap()
            .at(63, 63)
            .unwrap()
            .rect
            .width,
        64
    );
}

#[test]
fn transform_skip_presence_depends_on_the_coded_luma_tu() {
    // 128x96 CTU64, no WPP or loop filters except deblocking.
    // MaxTsSize=16: the only coded Y in POC 1 is the last 32x32
    // TU of the 64x32 CU at (64,64). No luma TS flag is present.
    let luma = check_tb32(
        include_bytes!("../vtm-tb32-luma.vvc"),
        &[],
        "48fd8e71f054aaa632950b1e6cb11ca1f15190dfa3dcb711274d3d2c524b12bc",
        "54a3a463add57a5606eba9ebb78dabbadbfe6a4c17544f265a9fdc81367cde0d",
        [
            "5068e267d545c8c5a9f0e570d309d7b7644fdc14d73ebfdc6ce6b46a02254ce0",
            "72b97172e98835e97c641b5cdc2c1b986516be3c007662784a5c5630040441e2",
            "4ae2d25882e2f557007f508abe8a38ed901ecf7c6a87e4d0e253cd5c031c2fdc",
        ],
    );
    // MaxTsSize=32, same partition and coded Cb/Cr, but no coded
    // luma in POC 1. Chroma TS flags remain independently present.
    let chroma = check_tb32(
        include_bytes!("../vtm-tb32-chroma.vvc"),
        &[],
        "48fd8e71f054aaa632950b1e6cb11ca1f15190dfa3dcb711274d3d2c524b12bc",
        "8c2447dc025fc977e706db1a9945f0c5ebc1bce41f0b4642c1a210c60d8227b0",
        [
            "5068e267d545c8c5a9f0e570d309d7b7644fdc14d73ebfdc6ce6b46a02254ce0",
            "542b64dc607e2a427dc7d61972d2a59434df68b22727ee99d85df648e3690256",
            "c605877426242c9af92797afe903524b549f9986cc97f7964e944a2d7075e0b2",
        ],
    );
    for pic in [&luma[1], &chroma[1]] {
        let map = pic.block_map().unwrap();
        assert_eq!(map.units().len(), 4);
        let last = map.at(96, 64).unwrap();
        assert_eq!(
            last.rect,
            Rect {
                x: 64,
                y: 64,
                width: 64,
                height: 32
            }
        );
        assert!(!last.skip);
    }
}

#[test]
fn inter_luma_skip_is_read_for_the_last_coded_transform() {
    // VTM codes the Y flag only at (96,64) in POC 1, with and
    // without the deblocking filter. Both pictures feed POC 2.
    let expected = alongside(include_bytes!("../vtm-tb32-luma.vvc"), BUDGET);
    for stream in [
        include_bytes!("../vtm-tb32-ts32.vvc").as_slice(),
        include_bytes!("../vtm-tb32-ts32-no-filters.vvc").as_slice(),
    ] {
        compare_tiled_skip(stream, &expected);
    }
}

// VTM 24.0, 10-bit 4:2:0, DualITree=1 and Log2MaxTbSize=5.
// D_BLOCK_STATISTICS_ALL supplies the original luma CU trace. The
// chroma tree has its own splits and must not add overlapping CUs.
#[test]
fn dual_transform_trees_share_the_cabac_stream_and_keep_component_boundaries() {
    // 144x144 CTU64, MIP and CCLM on the first 64x64 region.
    // Every component has four TBs. Damage the last WPP row after
    // both trees and ensure that neither pixels nor context survive.
    let stream = include_bytes!("../vtm-wpp-tb32-dual-p.vvc");
    let p = check_tb32(
        stream,
        &[37, 31],
        "bc6a637349b03131a42feedb9477d3f1e338f4616902d8d6a044c21095ab8c1d",
        "2d7a74b0a3f60ca8db7777846bde3efdde155843101bbf22309b46091402bdd4",
        [
            "29c478cf26f4d06cbed05ddecce2926f77152bd64f0f9cbc4637e9d5947534ac",
            "40933fcac39bd41cf962818c42c1e12ef7512f8e38ef03c0c225c218fa30dbfb",
            "6e027d669b3be057b66883aed38a215117cd4416c1adeff174d3d11d04866bd8",
        ],
    );
    let y = p[0].block_map().unwrap().at(63, 63).unwrap();
    assert_eq!((y.rect.width, y.rect.height, y.intra_mode), (64, 64, None));
    check_intra_row_tail(
        stream,
        246,
        [2, 81, 2],
        [
            "40933fcac39bd41cf962818c42c1e12ef7512f8e38ef03c0c225c218fa30dbfb",
            "6e027d669b3be057b66883aed38a215117cd4416c1adeff174d3d11d04866bd8",
        ],
    );

    // 104x88 with no wavefronts. Both trees split implicitly at
    // the right and bottom edges, including the final 8x8 corner.
    let edge = check_tb32(
        include_bytes!("../vtm-dual-tb32-edge.vvc"),
        &[],
        "71afa1e421d87667f59e47ed98a4b6f5bcb6ec1fe7c69fec4d2bf4dc8967fa7d",
        "2fd69f8d13a28e52a35a7cb234520d03f9200a73f52f4f1a36178a3a90dda7ba",
        [
            "4a2a8a4384478afe2fd1e6d120191a66e6221d70682fec6a314637a929a4ca56",
            "8e05657aa890cda3f7b42444a85af78293c5991802a4a0c95dfb429aeb444ac0",
            "9ed05542bde54366b4b507abe656e04c60e58e6187bf70ae75a983260bc59f17",
        ],
    );
    let corner = edge[0].block_map().unwrap().at(103, 87).unwrap();
    assert_eq!(
        (corner.rect.width, corner.rect.height, corner.qt_depth),
        (8, 8, 3)
    );
}

#[test]
fn dual_chroma_uses_the_original_cu_centre_for_mode_and_qp() {
    // CTU128, implicit WPP offsets and two following B pictures.
    // At (0,64) the 64x64 chroma CU uses IntraPredModeC=50.
    // Sampling the first TB centre would remap that mode to 66.
    let b = check_tb32(
        include_bytes!("../vtm-wpp-tb32-dual-b.vvc"),
        &[],
        "adcd786c6653a0de5af72c97e9761655fc82fe77a556dc8380af0d4c89e6ea8a",
        "6bff844eab302053542c0b44742a6ca713f4cddecfc31af5af290b7f5923c9e1",
        [
            "5c50664c5a8e53025870626a8db1a18b9bce107943a57a09e7edbbf6807bc84d",
            "2e975fd27b79feddfe4249c9479818063cd0f7152e64f87d5bc6d9eba3251576",
            "8e70d2ee8fc72d1c7a6ad21a961f6e3aa00e6b14ea0317a4052bae4219822c9e",
        ],
    );
    let map = b[0].block_map().unwrap();
    assert_eq!(map.ctu_size, 128);
    assert_eq!(map.at(16, 80).unwrap().intra_mode, Some(50));
    assert_eq!(map.at(32, 96).unwrap().intra_mode, Some(0));

    // A checkerboard in the top-left quarter changes the local
    // QpY. VTM reports QP_Chroma=22 for the entire first chroma CU.
    let qp = check_tb32(
        include_bytes!("../vtm-dual-tb32-qp.vvc"),
        &[178, 163],
        "71b35c81108c6415b4fad741dcc2d6f1c0e6a677e2698e843e9b12bf175abc73",
        "88d87eab5ff0099ad0799ad66c1a88fcdccdf634e6c9f3cb675fb1e606e87a08",
        [
            "13d2e3c0663c3a5813179c1157bac9e598b5b4e3907a754bc589c45dcd5d6ae6",
            "3b96424c25f7401d40c40af958ae24bdc01f55fb7e7b996516ef14acbcf9361a",
            "85b27777de3a979f210586af3f5a18297389d3889e070e2a26f16d3c611b4b95",
        ],
    );
    let map = qp[0].block_map().unwrap();
    assert_eq!(map.at(16, 16).unwrap().qp_y, 30);
    assert_eq!(map.at(32, 32).unwrap().qp_y, 22);
}

// VTM 24.0 low-delay P, synthetic 128x128 4:2:0 bars and sparse
// chroma impulses, CTU64, WPP, DualITree, IBC, MaxTbSizeY=32.
fn check_dual_bdpcm(stream: &[u8], log2_ts_minus2: u8, pixels: &[&str]) -> Picture {
    let pictures = alongside(stream, BUDGET);
    let frames = without_suffix_sei_from(stream, 0);
    assert_eq!(pictures.len(), pixels.len());
    assert_eq!(frames.len(), pictures.len());
    let seq = frames[0].config().sequence();
    assert_eq!(
        seq.sps_log2_transform_skip_max_size_minus2,
        Some(log2_ts_minus2)
    );
    assert_eq!(seq.sps_max_luma_transform_size_64_flag, Some(false));
    let mut cold = Decoder::with_block_maps(1);
    for (i, ((frame, pic), &expected)) in frames.iter().zip(&pictures).zip(pixels).enumerate() {
        assert!(pic.hash_checks().eq([HashCheck::Compared {
            method: HashMethod::Md5,
            y: true,
            chroma: Some([true, true]),
        }]));
        let bare = if i == 0 {
            let idr = cold.decode(frame).unwrap().unwrap();
            assert_eq!(idr.block_map(), Err(BlockMapError::BudgetExceeded));
            idr
        } else {
            cold.decode_without_block_map(frame).unwrap().unwrap()
        };
        assert_eq!(bare.hash_checks().count(), 0);
        assert_eq!(native_sha256(&bare), expected);
        assert_eq!(native_sha256(pic), expected);
    }
    let idr = pictures.into_iter().next().unwrap();
    let map = idr.block_map().unwrap();
    assert_eq!(map.units().len(), 4);
    for y in [0, 64] {
        for (x, mode) in [(0, Mode::Intra), (64, Mode::Ibc)] {
            let unit = map.at(x, y).unwrap();
            assert_eq!(unit.mode, mode);
            assert!(std::ptr::eq(unit, map.at(x + 63, y + 63).unwrap()));
        }
    }
    idr
}

#[test]
fn dual_chroma_bdpcm_retains_the_original_cb_size_and_cu_edges() {
    // MaxTsSize=32: all four 32x32 chroma blocks use vertical BDPCM.
    // With MaxTsSize=16 the same source has no BDPCM bins, even
    // though each 16x16 chroma TB is eligible for transform skip.
    check_dual_bdpcm(
        include_bytes!("../vtm-dual-tb32-bdpcm-v.vvc"),
        3,
        &[
            "c6d45fd9f25bf03c2671c612bb3afb0b27c92aa90f6653bada2f6593b1e916d1",
            "71bd207f3fcd11f7c64d1b19ea6a3505c71eeeabb7d7fde5bd92e4bc7326ed53",
            "bf7b32b8e2ab08818538e411ea6d850800559abce2cd0e6d247c35de41a5ca10",
        ],
    );
    check_dual_bdpcm(
        include_bytes!("../vtm-dual-tb32-ts16.vvc"),
        2,
        &["207fa9da177eedd43ad94efabd04b5adb1665528d35fadc6e9738edbca2949a9"],
    );

    // Horizontal BDPCM at luma (0,64). Both streams share the
    // first slice. Deblocking changes Cb and Cr at x=29..34.
    let on = include_bytes!("../vtm-dual-tb32-bdpcm-h.vvc");
    let off = include_bytes!("../vtm-dual-tb32-bdpcm-h-off.vvc");
    let first_vcl = |bytes: &[u8]| {
        assemble(bytes)[0]
            .units()
            .iter()
            .find(|(nal, _)| nal.header().nal_unit_type.is_vcl())
            .unwrap()
            .0
            .clone()
    };
    assert_eq!(first_vcl(on), first_vcl(off));
    let filtered = check_dual_bdpcm(
        on,
        3,
        &[
            "62c4fd2b7ad257d215dc37bc073b90ecfb28a2d6adac23968f990d19d512a9fc",
            "85d40b3850bae13e527283556c97880d411f5cbf39471f1e7099732d10976844",
            "6e40853d20c3f5608418781cb7719141a1b526f41db30706171272077238a121",
        ],
    );
    let unfiltered = check_dual_bdpcm(
        off,
        3,
        &["2cb5e5690c18b0e1829f546a269f78eee08b66060b6422ea37425c242b4fd3ab"],
    );
    let changes = std::array::from_fn(|component| {
        filtered
            .rows(component)
            .flatten()
            .zip(unfiltered.rows(component).flatten())
            .filter(|(a, b)| a != b)
            .count()
    });
    assert_eq!(changes, [2920, 384, 384]);
}

#[test]
fn dual_chroma_offsets_and_transform_skip_follow_the_first_coded_tu() {
    // Sparse chroma impulses. The first TU has no residual. At
    // (16,0) only Cr uses TS, at (16,16) both components do. The
    // 64x64 luma CU has no coded Y, even with MaxTsSize=32.
    let stream = include_bytes!("../vtm-dual-tb32-chroma.vvc");
    let chroma = check_tb32(
        stream,
        &[160],
        "093d0dd5e65e367ead84842dadac1f3052c3fe44d43abedf19814b24d62b1f58",
        "c5fe67d663bee04fa47eacaeb67660ca4c86090fd1635d713a415d45845f6416",
        [
            "deb8ae5d4ba87df960d1ac29f26d1ab32af36a1552ecc760dfa738a48dac3c9c",
            "0c18c91177373e17f7be9c8ebe28a9c4a5302afc69095c3d17153cba255a48f6",
            "55d4f6d73ffbaf887633731f466256e9833a9b079cc58f3b0e7f6f109eb75644",
        ],
    );
    assert_eq!(
        assemble(stream)[0]
            .config()
            .sequence()
            .sps_log2_transform_skip_max_size_minus2,
        Some(3)
    );
    assert_eq!(
        chroma[0]
            .block_map()
            .unwrap()
            .at(63, 63)
            .unwrap()
            .rect
            .width,
        64
    );

    // Both 64x8 and 8x64 chroma CUs in luma coordinates. At
    // (0,64) the second TU reads adjustment 1, shared with the next
    // CUs at (0,80) and (0,96). The rightmost pair uses adjustment 2
    // in the first CTU row.
    let rect = include_bytes!("../vtm-dual-tb32-rect.vvc");
    check_tb32(
        rect,
        &[279, 279],
        "4a5391f717934bc6b402ead92e673c8eda479f23193274cb5946d5341f67eab6",
        "f4a1937bbd7fb0e1deba3baea08c5a39d1517060c62ae9d480ecbdf2857b9ce7",
        [
            "5308f11ecbcc9c375cc2eec8406d55243199efd9fc5c13b6af57a2256d4f8fae",
            "8eb7320faf23afa7b4a7d8a50febc56374956ab958989346cecf4a0e8b93568f",
            "4c57a09b29083e0643791a40a9b0f10f7020e26ffe757a9a1b466c9a354d51c9",
        ],
    );
    let frames = assemble(rect);
    assert_eq!(frames[0].config().picture().pps_cb_qp_offset_list, [3, -4]);
    assert_eq!(
        frames[0]
            .picture_header()
            .ph_cu_chroma_qp_offset_subdiv_intra_slice,
        Some(0)
    );
}

#[test]
fn dual_luma_reads_the_transform_flag_in_the_fourth_tu() {
    // VTM produces identical YUV for these two streams. Only the
    // second one signals a zero Y transform_skip_flag at (32,32).
    let valid = include_bytes!("../vtm-dual-tb32-luma.vvc");
    let good = check_tb32(
        valid,
        &[175],
        "11c3f0efeddd95be57776821f59ab671f375e2b8011b6aeb039707498e3fb8c8",
        "1838423f09a7b2180dc6f48bf2ae9178c7c46c03afbb1862f35853ff02e89f91",
        [
            "76b7e0e7b8a4a6b59cecc61238cc043bf6954d1bd8d7206b0817df9aa116972d",
            "1622a9cbe3027c1fb45ca8ec8760e7c97d6e06c1e4d5a00c9b33dd6cc76809bd",
            "c30e2ff0423122c16bec7f30e10dbac0af749c2c12bf07cae1b5c824e11b2502",
        ],
    );
    let stream = include_bytes!("../vtm-dual-tb32-ts32.vvc");
    assert_eq!(
        assemble(stream)[0]
            .config()
            .sequence()
            .sps_qtbtt_dual_tree_intra_flag,
        Some(true)
    );
    compare_tiled_skip(stream, &good);
}

fn flip_row_control(
    bytes: &'static [u8],
    index: usize,
    path: &str,
    bits: std::ops::Range<usize>,
) -> Vec<u8> {
    use codec_vvc::{VvcAnnexB, VvcNaluHeader, access::VvcPictureHeader};
    use wire_codec::{WireDecode, WireInspectWith};

    let frames = assemble(bytes);
    let stream = VvcAnnexB::decode_exact(bytes::Bytes::from_static(bytes)).unwrap();
    let unit = stream
        .units()
        .iter()
        .filter(|u| u.nal.header().nal_unit_type == VvcNaluType::PhNut)
        .nth(index)
        .unwrap();
    let report =
        VvcPictureHeader::inspect_bytes_with(unit.nal.payload().clone(), frames[index].config());
    assert_eq!(&report.parsed.unwrap(), frames[index].picture_header());
    let span = report.tree.find_by_path(path).unwrap().span;
    assert_eq!(
        span.start.to_wire_bits() as usize..span.end.to_wire_bits() as usize,
        bits
    );
    // Change only the last bit of a ue(v), retaining all slice data.
    let mut damaged = bytes.to_vec();
    let last = span.end.to_wire_bits() as usize - 1;
    damaged[unit.nal_range.start + VvcNaluHeader::LEN + last / 8] ^= 0x80 >> (last % 8);
    damaged
}

fn check_mismatched_row_control(
    bytes: &'static [u8],
    index: usize,
    path: &str,
    bits: std::ops::Range<usize>,
    original: u32,
    value: fn(&codec_vvc::access::VvcPictureHeader) -> Option<u32>,
) {
    let frames = assemble(bytes);
    let damaged = flip_row_control(bytes, index, path, bits);
    let broken = assemble(&damaged);
    assert_eq!(value(frames[index].picture_header()), Some(original));
    assert_eq!(value(broken[index].picture_header()), Some(original - 1));
    for mut decoder in [Decoder::default(), Decoder::with_block_maps(BUDGET)] {
        for frame in &broken[..index] {
            decoder.decode_without_block_map(frame).unwrap().unwrap();
        }
        let Err(DecodeError::Backend(cause)) = decoder.decode(&broken[index]) else {
            panic!("unexpected result for a mismatched PH")
        };
        assert_eq!(
            cause.to_string(),
            "VVC CABAC subset 0 at slice data RBSP byte 0, local CTU row 0"
        );
        assert!(matches!(
            cause.source().unwrap().downcast_ref::<DecodeError>(),
            Some(DecodeError::Syntax(
                codec_vvc::VvcCodecError::InvalidField {
                    field: "end_of_subset_one_bit",
                    ..
                }
            ))
        ));
        assert!(matches!(
            decoder.decode(&frames[index + 1]),
            Err(DecodeError::MissingReference)
        ));
        assert!(decoder.decode(&frames[0]).unwrap().is_some());
    }
}

#[test]
fn changing_only_the_picture_split_limit_invalidates_the_first_cabac_row() {
    check_mismatched_row_control(
        PARTITION_PH,
        5,
        "rbsp.ph_log2_diff_max_bt_min_qt_inter_slice",
        22..25,
        2,
        |ph| ph.ph_log2_diff_max_bt_min_qt_inter_slice,
    );
}

#[test]
fn changing_only_the_quantization_group_depth_invalidates_the_first_cabac_row() {
    check_mismatched_row_control(
        WPP_QG_B,
        1,
        "rbsp.ph_cu_qp_delta_subdiv_inter_slice",
        14..17,
        2,
        |ph| ph.ph_cu_qp_delta_subdiv_inter_slice,
    );
    check_mismatched_row_control(
        WPP_CHROMA_B,
        1,
        "rbsp.ph_cu_chroma_qp_offset_subdiv_inter_slice",
        15..20,
        4,
        |ph| ph.ph_cu_chroma_qp_offset_subdiv_inter_slice,
    );
}

#[test]
fn row_failure_points_at_the_subset_and_invalidates_the_prediction_chain() {
    let entries = explicit_entries();
    // WPP_IMPLICIT POC 1 lengths are 14, 8, 7 and 3 bytes. Keep every
    // declared offset in bounds. VTM rejects all these mutations.
    for (stream, byte, mask, subset, start, row) in [
        (&entries[..], 1450, 8, 0, 0, 0),  // first entry one byte early
        (&entries[..], 1451, 8, 2, 22, 0), // third entry one byte late
        (WPP_INTER_MTS, 1859, 1, 0, 0, 0), // after explicit transform indices
        (WPP_INTER_MTS, 1892, 1, 1, 41, 1),
        (WPP_TS_INTER, 438, 1, 0, 0, 0), // regular coding with transform skip
        (WPP_TS_INTER, 592, 1, 1, 156, 1),
        (WPP_EDGE_QT, 323, 1, 1, 24, 1), // after inferred dual-tree splits
        (ROW_EDGE_QT, 434, 1, 0, 0, 1),  // stop bit after a partial CTU
        (RPR_TILE_SPLIT32, 1893, 1, 1, 25, 0), // final tile after 32x32 TUs
        (WPP_IMPLICIT, 1445, 1, 0, 0, 0), // invalid first offset register
        (WPP_IMPLICIT, 1458, 2, 0, 0, 0), // alignment one after first row
        (WPP_IMPLICIT, 1466, 1, 1, 14, 1), // padding after first tile
        (WPP_IMPLICIT, 1473, 1, 2, 22, 0), // padding after third subset
        (WPP_IMPLICIT, 1474, 128, 3, 29, 1), // invalid final offset register
        (WPP_IMPLICIT, 1476, 1, 3, 29, 1), // rbsp_trailing_bits()
        (WPP_INTRA_CCLM, 1505, 1, 1, 14, 1), // after the top-only CCLM CU
        (ROW_FILTERS_P, 4620, 1, 0, 0, 2), // SAO and CCALF in PH
        (ROW_ALF_B, 5589, 1, 0, 0, 2),   // CCALF without SAO
        (WPP_B32, 2085, 1, 2, 210, 2),   // third row at CTU size 32
        (WPP_RPR_P32, 1651, 1, 1, 53, 1), // 40x40 reference
        (WPP_CC_P, 4882, 1, 2, 506, 2),  // PH, missing stop bit
        (WPP_CC_B, 5520, 1, 2, 355, 2),  // SH, malformed trailing bits
        (RPR_CC_P, 6170, 1, 1, 205, 1),  // Cr CCALF, explicit entry
        (RPR_CC_B, 5302, 1, 1, 144, 1),  // luma ALF, implicit entry
        (WPP_DENSE, 1691, 1, 0, 0, 0),   // CTU row ends before tile
        (WPP_DENSE, 1944, 1, 1, 505, 1), // bottom of first tile
        (SAO_WIDE, 1403, 1, 0, 0, 1),    // row 1, same subset as row 0
        (WPP_GRID, 4773, 1, 2, 34, 2),   // last row of two-column tile
        (WPP_GRID, 4788, 1, 3, 55, 0),   // first row of one-column tile
    ] {
        let mut damaged = stream.to_vec();
        damaged[byte] ^= mask;
        let frames = assemble(&damaged);
        for (mut decoder, observe) in [
            (Decoder::default(), true),
            (Decoder::with_block_maps(BUDGET), true),
            (Decoder::with_block_maps(BUDGET), false),
        ] {
            decoder.decode(&frames[0]).unwrap().unwrap();
            let result = if observe {
                decoder.decode(&frames[1])
            } else {
                decoder.decode_without_block_map(&frames[1])
            };
            let error = result.err().unwrap();
            let DecodeError::Backend(cause) = error else {
                panic!("unexpected failure at {byte}: {error:?}")
            };
            assert_eq!(
                cause.to_string(),
                format!(
                    "VVC CABAC subset {subset} at slice data RBSP byte {start}, local CTU row {row}"
                )
            );
            let source = cause.source().unwrap();
            if let Some(expected) = match byte {
                1691 => Some("end_of_subset_one_bit"),
                1944 => Some("end_of_tile_one_bit"),
                1403 => Some("end_of_slice_one_bit"),
                1458 => Some("byte_alignment_bit_equal_to_one"),
                438 | 1466 | 1473 | 1859 | 4773 | 4788 => Some("byte_alignment_bit_equal_to_zero"),
                434 | 1892 | 4882 | 2085 => Some("rbsp_stop_one_bit"),
                323 | 592 | 1476 | 1505 | 1651 | 1893 | 4620 | 5302 | 5520 | 5589 | 6170 => {
                    Some("rbsp_alignment_zero_bit")
                }
                _ => None,
            } {
                let error = source.downcast_ref::<DecodeError>().unwrap();
                assert!(
                    matches!(error,DecodeError::Syntax(codec_vvc::VvcCodecError::InvalidField{field,..}) if *field == expected),
                    "byte {byte}, expected {expected}, got {error:?}"
                );
            }
            assert!(matches!(
                decoder.decode(&frames[2]),
                Err(DecodeError::MissingReference)
            ));
        }
    }
}

// VTM 24.0. Repeat the 96x96 source in a 192x192 frame. CTUSize=64,
// TileColumnWidthArray=2 and TileRowHeightArray=3, two unequal tiles.
const WPP_GRID: &[u8] = include_bytes!("../vtm-rpr-wpp-grid.vvc");

#[test]
fn each_tile_starts_new_contexts_and_has_one_subset_per_row() {
    // Reproduce the independent EntryPointsPresent=0 control. Only the
    // SPS and three slice headers differ, with identical VTM output.
    let b = WPP_GRID;
    let implicit = [
        &b[..16],
        &[0x8e],
        &b[17..164],
        &[0xfc],
        &b[172..4714],
        &[0x78],
        &b[4719..4918],
        &[0x3c],
        &b[4924..],
    ]
    .concat();
    for (stream, offsets) in [(b, &[21, 11, 20, 14, 8][..]), (&implicit[..], &[][..])] {
        check_rows(
            stream,
            offsets,
            "53ba8de52a5b358918c02baaa4a745f1d33895ec00cea0230e7430900b4acf16",
            [
                "1b1b78388466d8d3ad8a0f13b87997a7c9b659689fbc7e828481d8060b79b690",
                "e067d76615d9324336ea2bd032f9f0781d33ce2f3ea3a168b38414ce398bcc95",
                "9b6e51fd3fbbc2222a8f342714d2be4e03ee0bd0b8efbbb6a1ab0d714d3db8c3",
            ],
        );
    }
}

// VTM 24.0, same 96x96 source and two-row tile as SAO_WIDE with
// WPP and explicit entries. The two top CTUs in POC 1 move by 2
// and 6 luma samples. The lower-left CTU must ignore the latter.
// TMVPMode=2 uses POC 1 as the unscaled ColPic for POC 2 only.
const WPP_MMVD: &[u8] = include_bytes!("../vtm-rpr-wpp-mmvd.vvc");
const WPP_MERGE: &[u8] = include_bytes!("../vtm-rpr-wpp-merge.vvc");
const WPP_AMVP: &[u8] = include_bytes!("../vtm-rpr-wpp-amvp.vvc");
const WPP_PREFIX: &[u8] = include_bytes!("../vtm-rpr-wpp-tmvp-prefix.vvc");

#[test]
fn wide_wpp_restores_first_ctu_contexts_and_excludes_above_right_motion() {
    const IDR: &str = "fa2a0dda5e18d6e539d04edfc80b10969c6f5af1a21daf7f9b1c8e3bbacbfb7d";
    const FIRST: &str = "6caa42ac7d0410ce069b0be222d59d1d8aa1458c20e1ea5fe21e0b29ff99112a";
    for (stream, trace, pixels, above_right, current) in [
        (
            &include_bytes!("../vtm-rpr-wpp-wide.vvc")[..],
            "fa359d21846838b25239a759dcb0e27307333f164e90a0a714a6d2d6b592dcc0",
            [
                IDR,
                "dc2c7bb0b22cb0a7dd1ddefbe36171adbb6e638e01fe4da2cdd2940db30f5013",
                "79d022736011d8c9aac85831fd0ce150953643ab418f5fe6a9a4868b516a9e6c",
            ],
            32,
            -32,
        ),
        (
            WPP_MMVD,
            "7345fe421e1b147705cbef2f81403d6f266ea2156cfb6d39ca3462e7082d5ade",
            [
                IDR,
                FIRST,
                "cb3bc417a5f0010b4851d3b8da398a1e4dbc64c7f7602308297040a188b6a067",
            ],
            96,
            -32,
        ),
        (
            WPP_MERGE,
            "dcaa96050b9ed5fac2cb66452288ae0071b2d99add508580a5c5ed45c1354931",
            [
                IDR,
                "be5f32f5e712994779c93106d5fb178747946a709ac1e692b952c3c9351eedb0",
                "bf8d75bdedb172e11a88c16121912dcc8099d3fb47318d229c55cc226e313033",
            ],
            96,
            0,
        ),
        (
            WPP_AMVP,
            "c8a78dd44519231702e3fab49fc44c00ea3230438c68091e2a80658611f922b6",
            [
                IDR,
                FIRST,
                "b5f0d10947dc7eb8799bbc3155c064baa020fda8429b6bcff1f78da64b4aa839",
            ],
            96,
            -32,
        ),
        (
            WPP_PREFIX,
            "fcd9b8f9f02ff2e7e719a0d2e91245db0c33718f6e3d72cdef46479db6c37669",
            [
                IDR,
                FIRST,
                "737d57f3291979e20f8830a13c4f7aa237fdfe98f68937f6a16aad3948e78db3",
            ],
            96,
            -32,
        ),
    ] {
        let pictures = check_rows(stream, &[18], trace, pixels);
        let p = &pictures[1];
        assert_motion(p, (63, 63), 0, 0, [0, 32]);
        assert_motion(p, (64, 63), 0, 0, [0, above_right]);
        assert_motion(p, (0, 64), 0, 0, [0, current]);
        let syntax = p.block_map().unwrap().at(0, 64).unwrap();
        assert!(syntax.merge);
        if stream == WPP_AMVP {
            let second = &pictures[2];
            for x in [63, 64] {
                assert_motion(second, (x, 63), 1, 0, [0, 128]);
            }
            assert_motion(second, (0, 64), 1, 0, [0, -64]);
            assert!(!second.block_map().unwrap().at(0, 64).unwrap().merge);
        }
        if stream == WPP_PREFIX {
            // POC 2 chooses A1 before B0 and the temporal candidate.
            assert_motion(&pictures[2], (48, 64), 1, 0, [0, -32]);
        }
    }
}

#[test]
fn wide_wpp_amvp_recognizes_different_slots_for_one_picture() {
    // VTM 24.0, MaxNumMergeCand=1, MMVD=0, TMVPMode=0. Setting
    // abs_delta_poc_st[0][9][1] to zero gives POC 2 the active
    // list [POC 1, POC 1]. VTM decoded the modified SPS with
    // unchanged PH and slices to obtain the trace and hashes.
    let pictures = check_rows(
        include_bytes!("../vtm-rpr-wpp-amvp-alias.vvc"),
        &[18],
        "2d8ebc54fb1e420740d4215965b4c1c4e6d446a7c90c7ce6189cc6e9c0aeba63",
        [
            "fa2a0dda5e18d6e539d04edfc80b10969c6f5af1a21daf7f9b1c8e3bbacbfb7d",
            "dc2c7bb0b22cb0a7dd1ddefbe36171adbb6e638e01fe4da2cdd2940db30f5013",
            "a54ee3bce9b059dda68b3c63efe058680a1f161c7dd66a6f32439299b363e262",
        ],
    );
    let p = &pictures[2];
    assert_motion(p, (64, 63), 1, 1, [0, 128]); // B0
    assert_motion(p, (63, 63), 0, 1, [0, 128]); // B1
    assert!(!p.block_map().unwrap().at(0, 64).unwrap().merge);
    assert_motion(p, (0, 64), 1, 1, [0, 64]);
}

// VTM 24.0 low-delay B, 96x96 4:2:0, CTUSize=64 and SAO. The
// two WPP streams below have one active slot per list in POC 2.
// L0 references POC 1 and L1 references POC 0. The explicit case
// disables MMVD and sets MaxNumMergeCand=1.
#[test]
fn wide_wpp_b_slices_select_and_scale_each_reference_before_updating_history() {
    const IDR: &str = "fa2a0dda5e18d6e539d04edfc80b10969c6f5af1a21daf7f9b1c8e3bbacbfb7d";
    for (stream, offset, merge, trace, pixels) in [
        (
            &include_bytes!("../vtm-rpr-wpp-b-mmvd.vvc")[..],
            14,
            true,
            "8b1efe04c4a883361cda47be5421f7935476cf3d750ba09a77be489a7a8562c0",
            [
                IDR,
                "dbcc3ea865adb6ecb45215ab1866b6320a075343a24234a1a01b6007c5d853de",
                "c7bb18525e5505f614d66f4b3e6eeaeb400d462e86b55fc2f4694308050ff21f",
            ],
        ),
        (
            &include_bytes!("../vtm-rpr-wpp-b-amvp.vvc")[..],
            13,
            false,
            "c45fefbc527ca81b194d438f930d9364e83e92309c07882b419ffdb1f158b35f",
            [
                IDR,
                "716446ff4df8e3b6efc8b642b3a6b95a033860a261dc3b52bb447f3c20a492dd",
                "f69db98c3d4f9f6753a1ace5acfbd6d48d5d00cb6c9867dd44d505cbd96c4902",
            ],
        ),
    ] {
        let pictures = check_rows(stream, &[offset], trace, pixels);
        if merge {
            // The unrestricted walker instead selects B0, producing
            // uni-L0 (+64) and painting the next row and POC incorrectly.
            assert_motion(&pictures[1], (64, 63), 0, 0, [0, 96]);
            assert_eq!(
                pictures[1].block_map().unwrap().at(0, 64).unwrap().motion,
                InterMotion::Translational([Some(coded(0, 0, 0, -32)); 2])
            );
        }
        let unit = pictures[2].block_map().unwrap().at(0, 64).unwrap();
        assert_eq!(unit.merge, merge);
        assert_eq!(unit.skip, merge);
        assert_eq!(
            unit.motion,
            InterMotion::Translational([Some(coded(0, 1, 0, -32)), Some(coded(0, 0, 0, -64))])
        );
    }
}

#[test]
fn b_slice_sao_uses_the_signalled_row_and_tile_boundaries() {
    // Two one-column WPP tiles in the first stream. A single CABAC
    // engine across both rows, with WPP disabled, in the second.
    check_rows(
        include_bytes!("../vtm-rpr-wpp-b-tiles.vvc"),
        &[9, 7, 5],
        "9d2c9dcbc6db7fb23ad9c559eb5fc7f8ae758beb95a91da7883ebcb396034b6c",
        [
            "1a1e2c1f1e7e86ff152b077325e70e62dcfd4a12639a5f0e5eb495ea9046a612",
            "b695953bbaea1a93d22d339bc606e67de44cd3b6e9ad353a894d808ded59d952",
            "dbb019a0c01c3963cdc06d41411566d91f4dc5c61f30e4337c548effa76dac82",
        ],
    );
    check_rows(
        include_bytes!("../vtm-rpr-sao-b.vvc"),
        &[],
        "cbd246cd60aefca4a560b121026c2d008d0cd67841e18ced9b51d2107ed9d5fe",
        [
            "13f8a7242bd08319ad62b153647250aef0e1cbdd55234ade2b356cbee5fb7c11",
            "65059303924fd5950c780a90e405fc24303dba5861e9902f0c4882fa59539eae",
            "c647443403cce4ecb4303e903542b37d175f09587bdf699b69b6ac8a49521522",
        ],
    );
}

#[test]
fn wavefront_amvp_replaces_only_the_affected_reference_list() {
    // VTM 24.0, 96x96, CTUSize=64, MaxNumMergeCand=1, MMVD=0,
    // TMVPMode=0. Both streams use four-sample AMVR in POC 2 at
    // (0, 64). Compare every inter-picture leaf and all three planes.
    const IDR: &str = "fa2a0dda5e18d6e539d04edfc80b10969c6f5af1a21daf7f9b1c8e3bbacbfb7d";
    let p = &check_rows(
        include_bytes!("../vtm-rpr-wpp-amvp-disappear.vvc"),
        &[18],
        "0f4fd4dc39d3227168fc82192699846eaea6492f9ddb4eff98e421934e772286",
        [
            IDR,
            "6caa42ac7d0410ce069b0be222d59d1d8aa1458c20e1ea5fe21e0b29ff99112a",
            "131d75d98922d3bf1b7523faa2cbc2bd21f1bcafcc0d2498d9a185b8d97a3cc9",
        ],
    )[2];
    // Same vector, different pictures. Removing B0 leaves no matching
    // neighbour or history. The first slot is padded with zero.
    assert_motion(p, (64, 63), 1, 0, [0, 128]);
    assert_motion(p, (63, 63), 0, 1, [0, 128]);
    assert!(!p.block_map().unwrap().at(0, 64).unwrap().merge);
    assert_motion(p, (0, 64), 1, 0, [0, -64]);

    let b = &check_rows(
        include_bytes!("../vtm-rpr-wpp-b-amvp-diff.vvc"),
        &[13],
        "0e787c4a0c2b457208c036faffb119469aeca22604e412284b5439546f014f03",
        [
            IDR,
            "716446ff4df8e3b6efc8b642b3a6b95a033860a261dc3b52bb447f3c20a492dd",
            "4dc8f4279e4f10e5f146e2e1ca935bddeb541dfe9f79fdb7cb216ec4416a0dac",
        ],
    )[2];
    // B0 changes only L1. Its +96 rounds to +64 while B1's +32
    // rounds to zero, leaving the coded L1 delta (+128) intact.
    let map = b.block_map().unwrap();
    for (x, dy) in [(64, 96), (63, 32)] {
        assert_eq!(
            map.at(x, 63).unwrap().motion,
            InterMotion::Translational([None, Some(coded(0, 0, 0, dy))])
        );
    }
    let cu = map.at(0, 64).unwrap();
    assert!(!cu.merge);
    assert_eq!(
        cu.motion,
        InterMotion::Translational([Some(coded(0, 1, 0, 64)), Some(coded(0, 0, 0, 128))])
    );
}

#[test]
fn wavefront_restores_b2_only_if_its_motion_survives_both_duplicate_checks() {
    // VTM 24.0, 96x96 P, CTUSize=64, MMVD=0, TMVPMode=0. Give
    // each neighbour its own vertical displacement. POC 2 reuses
    // POC 1 unchanged, so errors in the motion field propagate.
    for (stream, entry, b1, b2, trace, pixels) in [
        (
            &include_bytes!("../vtm-rpr-wpp-b2.vvc")[..],
            5,
            64,
            32,
            // VTM selects B2 at merge_idx 3 after excluding B0.
            "865a6c45c81ed69a1acba7c48ebd71a5a728ec461e5c291b9fa4944370a50daf",
            "108fea2c50f2808f937f525bbbf9c8d62481c98c38c533f1bb1039ec67d45a62",
        ),
        (
            &include_bytes!("../vtm-rpr-wpp-b2-duplicate.vvc")[..],
            4,
            96,
            96,
            // B2 duplicates B1, leaving merge_idx 4 at the pairwise
            // average of B1 and A1, (96 - 32) / 2.
            "19a2a3cb5d07f1e0f5594f8463ec322c9d398c91d96e97289fa9a6322de33ffd",
            "aecdb21be10d74b96052008431616927945ef1fa68cc3950b9cd3cbe9a169a93",
        ),
    ] {
        let pictures = check_rows(
            stream,
            &[entry],
            trace,
            [
                "fa2a0dda5e18d6e539d04edfc80b10969c6f5af1a21daf7f9b1c8e3bbacbfb7d",
                pixels,
                pixels,
            ],
        );
        let first = &pictures[1];
        for (at, dy) in [
            ((63, 63), b1),
            ((31, 79), -32),
            ((64, 63), 128),
            ((31, 80), -96),
            ((31, 63), b2),
        ] {
            assert_motion(first, at, 0, 0, [0, dy]);
        }
        let cu = first.block_map().unwrap().at(32, 64).unwrap();
        assert!(cu.skip && cu.merge);
        assert_motion(first, (32, 64), 0, 0, [0, 32]);
        assert_motion(&pictures[2], (32, 64), 0, 1, [0, 0]);
    }
}

const WPP_TMVP_MMVD: &[u8] = include_bytes!("../vtm-rpr-wpp-b-temporal-mmvd.vvc");

#[test]
fn wavefront_reorders_spatial_and_temporal_candidates_before_selection() {
    // VTM 24.0, TMVPMode=2. POC 1 and POC 2 have matching scaling
    // windows, while POC 0 is resampled. POC 1 supplies the motion field.
    const IDR: &str = "fa2a0dda5e18d6e539d04edfc80b10969c6f5af1a21daf7f9b1c8e3bbacbfb7d";
    let pictures = check_rows(
        include_bytes!("../vtm-rpr-wpp-amvp-diff.vvc"),
        &[18],
        "6138de948bcb62885c116150a4429c79e132503fecc7ed7c129c8f7a882ac06a",
        [
            IDR,
            "6caa42ac7d0410ce069b0be222d59d1d8aa1458c20e1ea5fe21e0b29ff99112a",
            "db1394836e2be899be96be564bd506d27c189395f7d2dee4b14ebbe433f6353f",
        ],
    );
    // The requested reference is L0[1]. Only B0 matches, so removing
    // it promotes Col to slot 0. Its distance doubles from one to two.
    assert_motion(&pictures[1], (64, 80), 0, 0, [0, -32]);
    let p = &pictures[2];
    assert_motion(p, (64, 63), 1, 0, [0, 160]);
    assert_motion(p, (63, 63), 0, 1, [0, 0]);
    assert!(!p.block_map().unwrap().at(0, 64).unwrap().merge);
    assert_motion(p, (0, 64), 1, 0, [0, -64]);

    let pictures = check_rows(
        include_bytes!("../vtm-rpr-wpp-tmvp-col.vvc"),
        &[1],
        "cfa20b987215eaad4434bf4f8b28de70ec58804bfebd0bcce48a1d8c29a80237",
        [
            IDR,
            "85dc5cfd17207d3a0ed74c468763b59f0b4fad51cc614567aaf4b168897d74b5",
            "a8b7cb19f4d8ccb4a0f066d9cee4337953e0bc781709b13fa6053e3b30872d67",
        ],
    );
    // Merge index 1 selects Col after B1. The unrestricted B0 is +96.
    assert_motion(&pictures[1], (64, 80), 0, 0, [0, 0]);
    let p = &pictures[2];
    assert_motion(p, (64, 63), 0, 1, [0, 96]);
    assert_motion(p, (63, 63), 0, 1, [0, 32]);
    assert!(p.block_map().unwrap().at(0, 64).unwrap().merge);
    assert_motion(p, (0, 64), 0, 1, [0, 0]);
}

#[test]
fn wavefront_b_uses_the_signalled_collocated_list_for_both_directions() {
    // VTM 24.0 low-delay B, one active slot on each list. In both
    // streams POC 1 is ColPic and POC 0 is resampled.
    for (stream, col_list, motion, trace, last) in [
        (
            WPP_TMVP_MMVD,
            0,
            // The bottom-right test is outside the picture. Merge index
            // 1 selects the centre of ColPic. Apply MMVD to both halves.
            [coded(0, 1, 0, 32), coded(0, 0, 0, 64)],
            "3902399627ae94dada1e0c961fdc6d4859d15ae4d322fe0499fbae5ed45fface",
            "ef93e56afee01b45566b9f1a591992da996c9dd0e71bb3803782e350c8cabe35",
        ),
        (
            &include_bytes!("../vtm-rpr-wpp-b-temporal-amvp.vvc")[..],
            1,
            // MaxNumMergeCand=1, MMVD=0. The original AMVP flags are
            // 0 and 1. Removing B0 affects only L0.
            [coded(0, 0, 0, 0), coded(0, 1, 0, 96)],
            "a0d87302e28790f7e16b3ff8dff523729805c1a8ae13e0c3b7244944cb53124f",
            "c3f8b4ebaa0df76e0d3070f9d6f0181cc333563d9fb295081fd2fe19a77f1e59",
        ),
    ] {
        let frames = assemble(stream);
        assert_eq!(
            frames[2].slices()[0].collocated_reference(frames[2].picture_header()),
            Some((col_list, 0))
        );
        let pictures = check_rows(
            stream,
            &[13],
            trace,
            [
                "fa2a0dda5e18d6e539d04edfc80b10969c6f5af1a21daf7f9b1c8e3bbacbfb7d",
                "716446ff4df8e3b6efc8b642b3a6b95a033860a261dc3b52bb447f3c20a492dd",
                last,
            ],
        );
        let cu = pictures[2].block_map().unwrap().at(0, 64).unwrap();
        assert_eq!(cu.merge, col_list == 0);
        assert_eq!(cu.skip, cu.merge);
        assert_eq!(cu.motion, InterMotion::Translational(motion.map(Some)));
    }
}

// VTM 24.0, 96x96, CTUSize=64, WaveFrontSynchro=1, SAO=1.
// The angular P and CCLM B vectors extend a patch diagonally to x=64.
// In the CCLM vector the patch's Cb/Cr follow the luma gradient with
// opposite slopes. D_BLOCK_STATISTICS_ALL reports MDLM_T (69).
const WPP_INTRA_CCLM: &[u8] = include_bytes!("../vtm-rpr-wpp-intra-cclm.vvc");

#[test]
fn wavefront_intra_limits_reference_samples_before_substitution_and_cclm() {
    // Without the limit, the last two streams differ from DecoderApp
    // in [563, 156, 152] and [339, 148, 163] Y/Cb/Cr samples on POC 1.
    let dense = &include_bytes!("../vtm-rpr-wpp-intra.vvc")[..];
    for (stream, offset, (x, width, height, mode), trace, pixels) in [
        (
            dense,
            763,
            (24, 4, 4, 21),
            "0b0a4221593421228c44e37d15bd70d5aee0e6b12fc26bf262a466ef82d95bb4",
            [
                "f35ad5fbc2a656d0e06f49f45674c7d85b0a2008ef7d083e1a4ece5b1312381f",
                "58b3d62a81fc534e6f6b10b8f783a7dced189925f5d9de85fa027c3943104d82",
                "c7a1733b641e410f510a3775561e62d599b2ac365efc3fffe8cb9ddae86f06da",
            ],
        ),
        (
            &include_bytes!("../vtm-rpr-wpp-intra-angular.vvc")[..],
            4,
            (32, 32, 32, 66),
            "ecc6d7d1184e7a6f4a011766a3d7b3658cf8d60ff6f305ac377bc787410208b9",
            [
                "c1a70fe12c19fc10e9e43af7a8ec0ba6c671cad4806e0cbe6d2b50e631585171",
                "5aba457e2ae4934bd8b9c0b5cdf879d84360116080f6446d6b5e4f05bfc4f20c",
                "f50fcbaed3cf2cdbc81cfd0af17efa3dfd899ac2e70a679109f11f1def05d16c",
            ],
        ),
        (
            WPP_INTRA_CCLM,
            13,
            (48, 16, 8, 60),
            "1ddae5bc52317c936fb50705d088fabfd31e8e6970953ac2a423666b35a57f5a",
            [
                "ed754d9f4917675bc69641c6c407d375225865bafa23fc0d64d4f0467a2755d8",
                "0a0804a6780e5eef3ddca40c4535d9a09f86a991a3bd188d6982b361f14bbe72",
                "3d24a0c83f02c92c286ca4ee9be866484e5b197e8547943e5524d3ede30e1737",
            ],
        ),
    ] {
        let pictures = check_rows(stream, &[offset], trace, pixels);
        let unit = pictures[1].block_map().unwrap().at(x, 64).unwrap();
        assert_eq!(
            unit.rect,
            Rect {
                x,
                y: 64,
                width,
                height
            }
        );
        assert_eq!(unit.mode, Mode::Intra);
        assert_eq!(unit.intra_mode, Some(mode));
        assert_eq!(unit.motion, InterMotion::NotInter);
        let next = pictures[2].block_map().unwrap().at(48, 64).unwrap();
        if stream == dense {
            assert_eq!(next.intra_mode, Some(19));
        } else {
            let mv = coded(0, 1, 0, 0);
            assert_eq!(
                next.motion,
                InterMotion::Translational([Some(mv), (stream == WPP_INTRA_CCLM).then_some(mv)])
            );
        }
    }
}

#[test]
fn wavefront_temporal_support_checks_the_slot_and_only_active_distances() {
    let frames = assemble(WPP_TMVP_MMVD);
    let mut order = super::VvcOutputOrder::default();
    let mut support = super::DecodeSupport::default();
    for au in &frames[..2] {
        support
            .advance(au, &order.observe(au, ()).unwrap())
            .unwrap();
    }
    let last = &frames[2];
    let batch = order.observe(last, ()).unwrap();
    let check = |candidate: &_| {
        let mut probe = support;
        let result = probe.advance(last, candidate);
        if result.is_err() {
            assert!(matches!(
                probe.advance(last, &batch),
                Err(DecodeError::MissingReference)
            ));
        }
        result
    };
    check(&batch).unwrap();
    let mut substituted = batch.clone();
    substituted.references[0].collocated = Some(substituted.references[0].lists[1][0].source);
    assert!(matches!(
        check(&substituted),
        Err(DecodeError::MissingReference)
    ));
    let mut scaled = batch.clone();
    scaled.references[0].lists[0][0].scale = scaled.references[0].lists[1][0].scale;
    assert!(matches!(
        check(&scaled),
        Err(DecodeError::InconsistentPicture)
    ));
    let mut wrong_target = batch.clone();
    wrong_target.references[0].lists[0][0].target = super::VvcReferenceTarget::ShortTerm(0);
    assert!(matches!(
        check(&wrong_target),
        Err(DecodeError::MissingReference)
    ));

    for delta in [-32768, -32767, 32767, 32768] {
        let mut candidate = batch.clone();
        let mut binding = candidate.references[0].lists[1][0];
        let poc = batch.poc + delta;
        binding.target = super::VvcReferenceTarget::ShortTerm(poc);
        binding.source = VvcReferenceSource::Picture { id: (), poc };
        candidate.references[0].lists[1][0] = binding;
        if delta == -32768 || delta == 32768 {
            assert!(matches!(
                check(&candidate),
                Err(DecodeError::InconsistentPicture)
            ));
        } else {
            check(&candidate).unwrap();
        }
        // The same outlying POC in an inactive entry contributes to
        // neither NoBackwardPredFlag nor temporal motion scaling.
        let mut inactive = batch.clone();
        binding.active = false;
        inactive.references[0].lists[1].push(binding);
        check(&inactive).unwrap();
    }
}

#[test]
fn damaged_wavefront_tail_after_temporal_merge_invalidates_the_dpb() {
    // VTM rejects the final alignment bit in subset 1 after decoding
    // the MMVD CU. Replaying the valid last picture now needs a refresh.
    let valid = assemble(WPP_TMVP_MMVD);
    let mut bytes = WPP_TMVP_MMVD.to_vec();
    bytes[1587] ^= 1;
    let broken = assemble(&bytes);
    for mut decoder in [Decoder::default(), Decoder::with_block_maps(BUDGET)] {
        for au in &broken[..2] {
            decoder.decode(au).unwrap().unwrap();
        }
        let Err(DecodeError::Backend(cause)) = decoder.decode(&broken[2]) else {
            panic!("expected a subset failure");
        };
        assert_eq!(
            cause.to_string(),
            "VVC CABAC subset 1 at slice data RBSP byte 21, local CTU row 1"
        );
        assert!(matches!(
            cause.source().unwrap().downcast_ref::<DecodeError>(),
            Some(DecodeError::Syntax(
                codec_vvc::VvcCodecError::InvalidField {
                    field: "rbsp_alignment_zero_bit",
                    ..
                }
            ))
        ));
        assert!(matches!(
            decoder.decode(&valid[2]),
            Err(DecodeError::MissingReference)
        ));
        for au in &valid {
            decoder.decode(au).unwrap().unwrap();
        }
    }
}

#[test]
fn cross_tile_sao_reads_all_deblocked_neighbours_before_reference_reuse() {
    // VTM D_REC_CB_LUMA_LF on RPR_DBF_SAO shows 132 differences
    // before SAO. SAO changes 3484 Y samples, 20 of them on this edge.
    for (stream, [(first, a), (second, b)], changes) in [
        (
            RPR_SAO_ACROSS,
            [(1790, 8), (4491, 0x20)],
            [[47, 44, 51], [158, 138, 157]],
        ),
        (
            RPR_DBF_SAO,
            [(1308, 8), (1419, 0x20)],
            [[192, 0, 0], [630, 0, 0]],
        ),
        (
            RPR_JOINT_DBF,
            [(1402, 8), (1538, 0x20)],
            [[237, 117, 97], [592, 242, 201]],
        ),
        (
            RPR_TILE_SBT,
            [(1484, 8), (2792, 0x20)],
            [[128, 57, 55], [565, 231, 233]],
        ),
        (
            RPR_TILE_SKIP,
            [(1818, 8), (1971, 0x20)],
            [[182, 32, 28], [434, 62, 67]],
        ),
        (
            RPR_TILE_SPLIT32,
            [(1816, 8), (1908, 0x20)],
            [[183, 98, 69], [711, 225, 150]],
        ),
        (
            RPR_TILE_TU,
            [(925, 0x80), (1049, 2)],
            [[688, 183, 157], [1000, 310, 259]],
        ),
    ] {
        let mut isolated = stream.to_vec();
        isolated[first] &= !a;
        isolated[second] &= !b;
        let control = without_suffix_sei_from(&isolated, 1);
        let units = assemble(stream);
        let mut decoder = Decoder::with_block_maps(BUDGET);
        let mut local = Decoder::default();
        for (i, au) in units.iter().enumerate() {
            let sh = &au.slices()[0].controls;
            assert_eq!(sh.sh_sao_luma_used_flag, Some(true));
            assert_eq!(sh.sh_sao_chroma_used_flag, Some(true));
            let pic = decoder.decode(au).unwrap().unwrap();
            let other = local.decode(&control[i]).unwrap().unwrap();
            if i > 0 {
                assert_eq!(changed_samples(&pic, &other), changes[i - 1]);
            }
            if i == 1 {
                decoder.reset();
                assert!(matches!(
                    decoder.decode(&units[2]),
                    Err(DecodeError::MissingReference)
                ));
                decoder
                    .decode_without_block_map(&units[0])
                    .unwrap()
                    .unwrap();
                same_picture(
                    &pic,
                    &decoder.decode_without_block_map(au).unwrap().unwrap(),
                );
            }
        }
    }
}

// VTM 24.0 moving ramps, MinQT=64, MaxMTTHierarchyDepth=0
// for intra and inter. WPP: 104x88, dual tree, CTU64. Continuous:
// 160x136, single tree, CTU128, QP groups at subdivision 2.
const WPP_EDGE_QT: &[u8] = include_bytes!("../vtm-wpp-edge-qt-p.vvc");
const ROW_EDGE_QT: &[u8] = include_bytes!("../vtm-row-edge-qt-b.vvc");

#[test]
fn clipped_ctus_infer_quad_splits_below_min_qt_without_reading_a_bin() {
    for (stream, offsets, depth, mode_hash, motion_hash, pixels) in [
        (
            WPP_EDGE_QT,
            &[23][..],
            3,
            "087237585419d3bf52393d9c0b12a33b3a489efd25097c5a80e4961e65b878da",
            "0ca78e67cb54419fcfae9a1a8b47c7ae38e2cb541179b3f2aa0de041fa2696ee",
            [
                "81a7b56d80513db53e05ce592f665f33492c05a44f6efdb847f2c6fa50da25b1",
                "3a6afa327a0369b18cf8e3b48925173cee4517de7336e679e954c6b8d762dbde",
                "01493095026ce38de412b1875669e338903cea6dde4894202c3ef4f98307bedd",
            ],
        ),
        (
            ROW_EDGE_QT,
            &[],
            4,
            "3cdf1a70b7988c6f9515b247c9ca9c162254bada0e517e1699a2026ca7329428",
            "b8e65c09ff38172237144a058c2cb7987a87e02b8b874ae4ef0d945c7fd5d748",
            [
                "5fe9e902aba2a7aa8035f99d3f5ea1c867d642a8e18a122b29c75772307cc4d8",
                "291e1308759edb2dc13a2b9cdcb117923b3c987d1751f98ae29fd7610b498929",
                "74ce8c7190eb02c98fe257c593e50fca13f74fdd6676579a6746d2349c1aa943",
            ],
        ),
    ] {
        let frames = assemble(stream);
        let seq = frames[0].config().sequence();
        assert_eq!(seq.sps_max_luma_transform_size_64_flag, Some(true));
        assert_eq!(seq.sps_max_mtt_hierarchy_depth_inter_slice, 0);
        assert_eq!(
            seq.sps_qtbtt_dual_tree_intra_flag,
            Some(stream == WPP_EDGE_QT)
        );
        let pictures = check_rows(stream, offsets, motion_hash, pixels);
        assert_eq!(trace_digest(&pictures[..1], true), mode_hash);
        for pic in &pictures {
            let map = pic.block_map().unwrap();
            let last = map.at(map.coded_width - 1, map.coded_height - 1).unwrap();
            assert_eq!((last.rect.width, last.rect.height), (8, 8));
            assert_eq!((last.qt_depth, last.mtt_depth), (depth, 0));
        }
        replay_last_with_map(&frames, &pictures);
    }
}

// VTM 24.0, CTU64, Log2MaxTbSize=5. Replace a 16x16 checkerboard
// with a ramp or vertical stripes at POC 2. Alternate full and half
// resolutions. Only the full pictures have a tile grid. Each picture
// uses the previous one as its only active reference in each list.
const RPR_INTRA_COLS: &[u8] = include_bytes!("../vtm-rpr-tb32-cols-b.vvc");
const RPR_INTRA_TALL: &[u8] = include_bytes!("../vtm-rpr-tb32-tall-p.vvc");

#[test]
fn large_intra_tus_cross_tile_edges_before_the_next_resampling_step() {
    for (stream, offsets, flag, [x, y, width, height], trace, pixels, changes) in [
        // Four tile columns (B) and four tile rows (P), with no SAO.
        (
            RPR_INTRA_COLS,
            &[][..],
            165,
            [192, 64, 64, 64],
            "81d2935ff3c77010febe88fc9ac1cb096bba4ea73aaf1ed53b4cb2f5059f80fb",
            [
                "a47d79326a39a63dab5237869e571be0d46a9603fcf0513dcaa2a850e99c5ff4",
                "4063697e17078b47cb770f321c97da3ca961c1158e208dbbbf79096c749450fb",
                "daa36473f67a75a41f2e5db884cd83aeefe27dd6eae59919e401264644b445b4",
                "1b8f022f91ab3f36f962370d56e3b998f0a70ec97a271ebf777f9f43864b3725",
            ],
            [[1597, 400, 384], [593, 93, 84]],
        ),
        (
            include_bytes!("../vtm-rpr-tb32-rows-p.vvc").as_slice(),
            &[1][..],
            123,
            [64, 192, 64, 64],
            "40a2e542ed7f5110e16882836665f737a7c307ed7808227f9a68020d8e7df736",
            [
                "62dd3d06e3aeaf65ac5b93d66d3726529b6ae438afc1f67f727434e595e39289",
                "e4e93274669a23bfd5e01fb2db684b5125f711fa24e64cd5b9b578839ab2c73e",
                "14013ef4475aeba3fabe436bd1706ba06ec44e7c6758612ed767d532d76a4a2a",
                "b677dc9a98123b3d2c78e9319cc2090830168c53ed43d75a99f77005c8ed1093",
            ],
            [[1611, 384, 366], [599, 50, 54]],
        ),
        // A 2x2 grid with short edge tiles. WPP, MIP and implicit
        // lengths on B. No WPP on P, which includes 8x64 CUs and
        // joint chroma residuals. SAO follows the deblocking pass.
        (
            include_bytes!("../vtm-rpr-tb32-wide-b.vvc").as_slice(),
            &[][..],
            166,
            [128, 144, 64, 32],
            "85bc52e21d4fd05c0d301b1cd4a19bdb08e164424347e94dfc03f26bbac1ea15",
            [
                "6d3ec777c2eb8c51308bab43a35ce74fe65effccf8ebb6dc4be9702ffef9d241",
                "391b1afe7e783a365880d632597a70e2899b17ab57b921fc7050cb85d441060c",
                "01d1e7aca04880a87ad9cbcd92b498d66113e6c23de6dba40e721e75076a61cb",
                "e9a9d8cdc24dfc59422eba566bb7ab99fe3619a1cf0e483b19a5a032f8639d5e",
            ],
            [[1602, 421, 376], [636, 69, 58]],
        ),
        (
            RPR_INTRA_TALL,
            &[][..],
            125,
            [128, 64, 16, 64],
            "6efb148a9f3e6f794126984a5e38eac9f6f94f0e2f41901bb73ec69284fbe860",
            [
                "ed2d2695c4ba8aa1ab80d9b48866222e74ccf732fbf6dc74ec45c2192ea7128b",
                "dfdd46a56420f0950d1243da0f0d5541d5333dd7bf8428d6c38be0019d81a4a7",
                "6eeb692681163e33e7923c25a2eb2a5ab0be3cd2158e275055858a771945aa6c",
                "2da93b7989ab33f2c2120fcbbd4478ebae6e1e7085d41bb46a08bb3dfe9e60eb",
            ],
            [[1386, 417, 424], [574, 172, 165]],
        ),
    ] {
        let pictures = check_rows(stream, offsets, trace, pixels);
        let frames = assemble(stream);
        let leaf = pictures[2]
            .block_map()
            .unwrap()
            .at(x + width - 1, y + height - 1)
            .unwrap();
        assert_eq!(leaf.mode, Mode::Intra);
        assert_eq!(
            leaf.rect,
            Rect {
                x,
                y,
                width,
                height
            }
        );
        let grid = frames[2].config().picture().grid.as_ref().unwrap();
        assert_eq!(grid.pps_loop_filter_across_tiles_enabled_flag, Some(true));
        assert!(frames[3].config().picture().grid.is_none());
        let InterMotion::Translational(lists) =
            pictures[3].block_map().unwrap().at(0, 0).unwrap().motion
        else {
            panic!("expected a resampled reference")
        };
        assert_eq!(lists[0].unwrap().reference.poc(), Some(2));

        // Only change pps_loop_filter_across_tiles_enabled_flag.
        // DecoderApp gives identical POC 0 and 1. The POC 3 changes
        // are entirely due to reuse of the differently filtered POC 2.
        let mut isolated = stream.to_vec();
        isolated[flag] ^= 0x80;
        let control = without_suffix_sei_from(&isolated, 2);
        let grid = control[2].config().picture().grid.as_ref().unwrap();
        assert_eq!(grid.pps_loop_filter_across_tiles_enabled_flag, Some(false));
        let mut local = Decoder::default();
        let mut replay = Decoder::with_block_maps(BUDGET);
        for (i, au) in frames.iter().enumerate() {
            let other = local.decode(&control[i]).unwrap().unwrap();
            if i < 2 {
                same_picture(&pictures[i], &other);
            } else {
                assert_eq!(changed_samples(&pictures[i], &other), changes[i - 2]);
            }
            let replayed = if i == 3 {
                replay.decode(au).unwrap().unwrap()
            } else {
                replay.decode_without_block_map(au).unwrap().unwrap()
            };
            same_picture(&pictures[i], &replayed);
            if i == 3 {
                assert_eq!(pictures[i].block_map(), replayed.block_map());
            }
        }
    }
}

#[test]
fn incomplete_resampled_tiles_cannot_enter_the_next_picture() {
    // The eighth WPP subset and the fourth single-stream tile.
    // VTM rejects each altered last byte at BinDecoder::finish.
    for (stream, byte, subset, start, row) in [
        (RPR_INTRA_COLS, 1697, 7, 861, 1),
        (RPR_INTRA_TALL, 822, 3, 247, 0),
        // A fully decoded CC-ALF grid is insufficient to accept a
        // damaged final CABAC subset on the resampled P or B picture.
        (TILE_CC_P, 7486, 3, 1600, 0),
        (TILE_CC_B, 12495, 5, 2596, 0),
    ] {
        check_inter_tile_tail(stream, byte, 2, [subset, start, row]);
    }
}

fn check_inter_tile_tail(
    stream: &[u8],
    byte: usize,
    index: usize,
    [subset, start, row]: [usize; 3],
) {
    let mut damaged = stream.to_vec();
    damaged[byte] ^= 1;
    let broken = assemble(&damaged);
    for (mut decoder, observe) in [
        (Decoder::default(), true),
        (Decoder::with_block_maps(1), true),
        (Decoder::with_block_maps(BUDGET), true),
        (Decoder::with_block_maps(BUDGET), false),
    ] {
        for au in &broken[..index] {
            decoder.decode_without_block_map(au).unwrap().unwrap();
        }
        let result = if observe {
            decoder.decode(&broken[index])
        } else {
            decoder.decode_without_block_map(&broken[index])
        };
        let Err(DecodeError::Backend(cause)) = result else {
            panic!("expected an invalid tile tail")
        };
        assert_eq!(
            cause.to_string(),
            format!(
                "VVC CABAC subset {subset} at slice data RBSP byte {start}, local CTU row {row}"
            )
        );
        assert!(matches!(
            cause.source().unwrap().downcast_ref::<DecodeError>(),
            Some(DecodeError::Syntax(
                codec_vvc::VvcCodecError::InvalidField {
                    field: "rbsp_alignment_zero_bit",
                    ..
                }
            ))
        ));
        assert!(matches!(
            decoder.decode(&broken[index + 1]),
            Err(DecodeError::MissingReference)
        ));
    }
}

#[test]
fn crossing_tile_filter_processes_coded_inter_and_intra_edges_in_order() {
    let mut filtered = RPR_EDGES.to_vec();
    filtered[1337] |= 8; // POC 1 pps_loop_filter_across_tiles_enabled_flag
    filtered[1532] |= 0x20; // POC 2
    let units = without_suffix_sei_from(&filtered, 1);
    let control = alongside(RPR_EDGES, BUDGET);
    let mut plain = Decoder::default();
    let mut mapped = Decoder::with_block_maps(BUDGET);
    let pictures = units
        .iter()
        .map(|au| {
            let pic = mapped.decode(au).unwrap().unwrap();
            same_picture(&plain.decode(au).unwrap().unwrap(), &pic);
            pic
        })
        .collect::<Vec<_>>();
    assert_eq!(trace_digest(&pictures[1..], true), EDGE_TRACE);
    assert_eq!(changed_samples(&pictures[1], &control[1]), [135, 15, 8]);
    assert_eq!(changed_samples(&pictures[2], &control[2]), [253, 23, 24]);
    assert_eq!(
        native_sha256(&pictures[1]),
        "ee4e0da40ed0b2b1a318e0253cef500103fb015d42b3cd0d15f7717efd2dc8cb"
    );
    assert_eq!(
        native_sha256(&pictures[2]),
        "c3f072b728e42fed023e204ae51345e5416b255146094abeea720c8f2e7d5c13"
    );
}

#[test]
fn local_dual_trees_and_isp_keep_separate_chroma_and_luma_edges() {
    // VTM counts 491 nonempty luma CUs, 84 separate chroma CUs and
    // seven ISP splits. Toggle each P picture independently. POC 2
    // uses the filtered POC 1 and can itself affect only chroma.
    const FIRST: &str = "652a11677c5bf7b108bd69b32a056f6dc4d94545fb92255ee06f03cb5cd798d6";
    let control = alongside(RPR_WPP_SAO, BUDGET);
    for (enable, changes, hashes) in [
        (
            [true, false],
            [[113, 85, 77], [347, 142, 146]],
            [
                FIRST,
                "d1833e41023afceb845aae7a482424b89ddfbade843224bb96a15dd5dc3909ea",
            ],
        ),
        (
            [false, true],
            [[0, 0, 0], [0, 80, 74]],
            [
                "8932c77037d591edd6d4d170c5df7d338a283d8676d3bca4d9b35a021048ecd2",
                "70a8a551a79516238ed6425d587f8c703c570963fd0ca2462390dd7cbb3d72ba",
            ],
        ),
        (
            [true, true],
            [[113, 85, 77], [347, 222, 220]],
            [
                FIRST,
                "687850b2ed15581874b84087c8496b0bf73f877dac00b203eebbe776352503cc",
            ],
        ),
    ] {
        let mut crossing = RPR_WPP_SAO.to_vec();
        crossing[1774] |= u8::from(enable[0]) << 3;
        crossing[4522] |= u8::from(enable[1]) << 5;
        let units = without_suffix_sei_from(&crossing, 1);
        let mut plain = Decoder::default();
        let mut mapped = Decoder::with_block_maps(BUDGET);
        for (i, au) in units.iter().enumerate() {
            let pic = mapped.decode(au).unwrap().unwrap();
            same_picture(&plain.decode(au).unwrap().unwrap(), &pic);
            if i != 0 {
                assert_eq!(pic.block_map(), control[i].block_map());
                assert_eq!(native_sha256(&pic), hashes[i - 1]);
                assert_eq!(changed_samples(&pic, &control[i]), changes[i - 1]);
            }
        }
    }
}

#[test]
fn crossing_tile_filter_uses_the_selected_picture_even_for_zero_motion_skip() {
    // Replace the final tile with VTM's two-byte skip subset for a
    // repeat of POC 1. Omit the old suffix DPH. The left tile references
    // POC 0 and the right tile POC 1. All four MVs are still zero.
    let mut switched = [&rpr::WEIGHTED_TILES[..1496], &[0x46, 0x84]].concat();
    let filtered = alongside(&switched, BUDGET);
    assert_eq!(
        native_sha256(&filtered[2]),
        "fcd2d87c88860dcccc8ff18bb4f2c1cec4f771e1c0885dcf4f032e9ff89b48bc"
    );
    // Disable cross-tile filtering on both P pictures. DecoderApp
    // changes exactly 84 samples on POC 2 and none on POC 1.
    switched[1337] &= !8;
    switched[1450] &= !0x20;
    let pictures = alongside(&switched, BUDGET);
    assert_eq!(changed_samples(&filtered[2], &pictures[2]), [84, 0, 0]);
    let last = &pictures[2];
    let leaves = last.block_map().unwrap().units();
    assert_eq!(leaves.len(), 4);
    assert!(leaves.iter().all(|cu| cu.skip));
    assert_motion(last, (0, 0), 1, 0, [0, 0]);
    assert_motion(last, (64, 0), 0, 1, [0, 0]);
    assert_eq!(
        native_sha256(last),
        "d0b72d1e0645acd0a23a72c100a4c9bed83a8f1d76f916f5ac66e52c419b72db"
    );
}

fn changed_samples(a: &Picture, b: &Picture) -> [usize; 3] {
    assert_eq!(a.size(), b.size());
    std::array::from_fn(|plane| {
        a.rows(plane)
            .flatten()
            .zip(b.rows(plane).flatten())
            .filter(|(x, y)| x != y)
            .count()
    })
}

#[test]
fn crossing_tile_filter_uses_motion_even_with_a_common_reference() {
    // VTM 24.0 with WEIGHTED_TILES' IDR and PPSs. The two new input
    // pictures sample the reconstructed IDR two luma samples to the
    // right (left tile) and left (right tile). Keep the exact new PH
    // and TRAIL NALs, omitting the obsolete suffix hashes.
    let mut stream = [
        &rpr::WEIGHTED_TILES[..1350],
        &[
            0, 0x99, 0x28, 0x0d, 6, 0x8c, 0, 0, 0, 1, 0, 1, 0x21, 0xaa, 0x80, 0x8c, 0x60, 0x74,
            0x6d, 0x7b, 0xec,
        ],
        &rpr::WEIGHTED_TILES[1436..1463],
        &[
            0, 0x99, 0x28, 0x15, 0x23, 0x61, 0x80, 0, 0, 0, 1, 0, 1, 0x20, 0x94, 0xc0, 0x58, 0x84,
            0x46, 0x84,
        ],
    ]
    .concat();
    let pictures = alongside(&stream, BUDGET);
    assert_motion(&pictures[1], (0, 0), 0, 0, [32, 0]);
    assert_motion(&pictures[1], (0, 64), 0, 0, [32, 0]);
    assert_motion(&pictures[1], (64, 0), 0, 0, [-32, 0]);
    assert_eq!(
        native_sha256(&pictures[1]),
        "b657c963e1f050de64c5bf0341e9998b861f7a2773df7d02daedc4191312a1fb"
    );
    assert_eq!(
        native_sha256(&pictures[2]),
        "32c56bf1ee229aeb163b3e13e37ba1fc4fc2f0b5350f3acbc94941bf47e0b3cf"
    );
    let isolated = |data: &[u8]| {
        let mut bytes = data.to_vec();
        bytes[1337] &= !8;
        bytes[1385] &= !0x20;
        alongside(&bytes, BUDGET)
    };
    let other = isolated(&stream);
    assert_eq!(changed_samples(&pictures[1], &other[1]), [261, 0, 0]);
    assert_eq!(changed_samples(&pictures[2], &other[2]), [455, 0, 0]);

    // Repeat with the bottom-left CTU stationary. The VTM subsets
    // below have no coded residuals, but the first tile now has a
    // horizontal edge of its own. Filtering that edge twice is unsafe.
    stream[1366..1368].copy_from_slice(&[0x62, 0x7a]);
    stream.truncate(1412);
    stream.extend_from_slice(&[0x95, 0x40, 0x88, 0x42, 0x8d, 0x46, 0x84]);
    let filtered = alongside(&stream, BUDGET);
    let control = isolated(&stream);
    assert_eq!(changed_samples(&filtered[1], &control[1]), [251, 0, 0]);
    assert_eq!(changed_samples(&filtered[2], &control[2]), [69, 0, 0]);
    assert_eq!(
        native_sha256(&filtered[1]),
        "70801da8bbc1b0fbe29a2b205f10be831f97a12824417a326ddd8c4e96fe5750"
    );
    assert_eq!(
        native_sha256(&filtered[2]),
        "94180b34801113eb8943e7cc528e0e5e9904014fc96ef2266925857b4989742c"
    );
    assert_motion(&control[1], (0, 0), 0, 0, [32, 0]);
    assert_motion(&control[1], (0, 64), 0, 0, [0, 0]);
    assert_eq!(
        trace_digest(&control[1..], true),
        "6e50c15ac90712b0da9ea2f2c0dfe540ea5163d06e944531c93bd2e948619a5e"
    );
}

#[test]
fn tiled_biprediction_filters_both_directions_before_dpb_insertion() {
    // VTM 24.0 low-delay B. Same source and windows as WEIGHTED_B,
    // repeat POC 2 as POC 3. CTUSize=64, TileColumnWidthArray=1,
    // TileRowHeightArray=1 and RectSlicePositions="0 3".
    let stream = include_bytes!("../vtm-rpr-wp-grid-b.vvc");
    let pictures = alongside(stream, BUDGET);
    assert_eq!(pictures.len(), 4);
    assert_eq!(
        trace_digest(&pictures[1..], true),
        "c663399fb210a539729e0b57fbe54c47afbfdc4a7a25193229eab93137cb7c6b"
    );
    // Both lists choose POC 0 for the upper-left tile and POC 1
    // elsewhere. All motion vectors are zero.
    for cu in pictures[2].block_map().unwrap().units() {
        let (ref_idx, poc) = if cu.ctu_address == 0 { (1, 0) } else { (0, 1) };
        assert_eq!(
            cu.motion,
            InterMotion::Translational([Some(coded(ref_idx, poc, 0, 0)); 2])
        );
    }
    for cu in pictures[3].block_map().unwrap().units() {
        assert_eq!(
            cu.motion,
            InterMotion::Translational([Some(coded(0, 2, 0, 0)); 2])
        );
    }
    // Disable the two inter PPS crossing flags and remove the stale
    // suffix DPH. The difference is visible again on the next picture.
    let mut isolated = stream.to_vec();
    isolated[1416] &= !0x20;
    isolated[1541] &= !0x80;
    let units = without_suffix_sei_from(&isolated, 2);
    let mut plain = Decoder::default();
    let mut tiny = Decoder::with_block_maps(0);
    let mut replay = Decoder::with_block_maps(BUDGET);
    for (i, (pic, au)) in pictures.iter().zip(assemble(stream)).enumerate() {
        let control = plain.decode(&units[i]).unwrap().unwrap();
        assert!(pic.hash_checks().eq([HashCheck::Compared {
            method: HashMethod::Md5,
            y: true,
            chroma: Some([true, true]),
        }]));
        let skipped = tiny.decode(&au).unwrap().unwrap();
        same_picture(pic, &skipped);
        assert_eq!(skipped.block_map(), Err(BlockMapError::BudgetExceeded));
        let recovered = if i < 3 {
            replay.decode_without_block_map(&au)
        } else {
            replay.decode(&au)
        }
        .unwrap()
        .unwrap();
        same_picture(pic, &recovered);
        if i == 3 {
            assert_eq!(
                recovered.block_map().unwrap().units(),
                pic.block_map().unwrap().units()
            );
        }
        if i >= 2 {
            assert_eq!(
                native_sha256(pic),
                "7826f1e89948ab71fb0aaac7ef1426551f4f248c2b6632a8fa3c40207f81cffc"
            );
            assert_eq!(
                native_sha256(&control),
                "52650748789d68098e147a380912826006046f428afdd9948616fbea6e320ff8"
            );
            assert_eq!(changed_samples(pic, &control), [62, 0, 0]);
        } else {
            same_picture(pic, &control);
        }
    }
}

#[test]
fn budget_loss_and_per_picture_opt_out_do_not_poison_later_pictures() {
    let units = assemble(CROPPED);
    let mut decoder = Decoder::with_block_maps(16 * 1024);
    let mut plain = Decoder::default();
    for (i, unit) in units.iter().enumerate() {
        let expected = plain.decode(unit).unwrap().unwrap();
        let picture = if i == 1 {
            decoder.decode_without_block_map(unit)
        } else {
            decoder.decode(unit)
        }
        .unwrap()
        .unwrap();
        same_picture(&expected, &picture);
        match i {
            0 => assert_eq!(picture.block_map(), Err(BlockMapError::BudgetExceeded)),
            1 => assert_eq!(picture.block_map(), Err(BlockMapError::Disabled)),
            _ => assert!(picture.block_map().unwrap().retained_bytes() <= 16 * 1024),
        }
    }
    for picture in alongside(VTM, 0) {
        assert_eq!(picture.block_map(), Err(BlockMapError::BudgetExceeded));
    }
    for picture in alongside(VVENC, 0) {
        assert_eq!(picture.block_map(), Err(BlockMapError::BudgetExceeded));
    }
}

#[test]
fn replay_and_reset_retain_the_request_and_drop_reference_state() {
    let mut decoder = Decoder::with_block_maps(BUDGET);
    let units = assemble(CROPPED);
    let replay = |decoder: &mut Decoder| -> BlockMap {
        let first = decoder
            .decode_without_block_map(&units[0])
            .unwrap()
            .unwrap();
        assert_eq!(first.block_map(), Err(BlockMapError::Disabled));
        decoder
            .decode(&units[1])
            .unwrap()
            .unwrap()
            .block_map()
            .unwrap()
            .clone()
    };
    let map = replay(&mut decoder);
    assert!(matches!(
        decoder.decode(&units[3]),
        Err(DecodeError::MissingReference)
    ));
    assert!(matches!(
        decoder.decode(&units[2]),
        Err(DecodeError::MissingReference)
    ));
    assert_eq!(replay(&mut decoder), map);
    decoder.reset();
    assert_eq!(replay(&mut decoder), map);
    let damaged = units[0]
        .units()
        .iter()
        .map(|(nal, _)| {
            if !nal.header().nal_unit_type.is_vcl() {
                return nal.clone();
            }
            VvcNalUnit::try_new(nal.header(), nal.payload().slice(..nal.payload().len() / 2))
                .unwrap()
        })
        .collect();
    let damaged = VvcAccessUnit::try_new(None, damaged).unwrap();
    assert!(decoder.decode(&damaged).is_err());
    assert!(matches!(
        decoder.decode(&units[2]),
        Err(DecodeError::MissingReference)
    ));
    assert_eq!(replay(&mut decoder), map);
}

#[test]
fn cold_gdr_keeps_generated_slots_distinct_from_coded_samples() {
    let pictures = alongside(&refresh::inter_gdr(), BUDGET);
    let first = pictures[0].block_map().unwrap().at(0, 0).unwrap();
    let InterMotion::Translational([Some(motion), None]) = first.motion else {
        panic!("expected a short-term prediction")
    };
    assert_eq!(motion.reference, VvcReferenceSource::Generated { poc: 0 });
    let pictures = alongside(GDR_P, BUDGET);
    assert_eq!(pictures.last().unwrap().poc(), 11);
    assert!(pictures.last().unwrap().block_map().is_ok());
}
