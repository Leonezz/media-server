use super::{GDR_P, VTM, VVENC, assemble, refresh};
use codec_vvc::{
    VvcAccessUnit, VvcNalUnit,
    decode::{
        BlockMap, BlockMapError, DecodeError, Decoder, HashCheck, HashMethod, InterMotion, Mode,
        Picture, Rect, Translation,
    },
    output::VvcReferenceSource,
};
use sha2::{Digest, Sha256};

// Six synthetic 188x90 8-bit 4:2:0 pictures (moving 9x13 checkerboard
// beside a gradient). VVenC 1.14.0 --preset faster -t 1 -q 28 -r 24
// -dph 1 --additional ALF=0:CCALF=0:DualITree=0:CTUSize=128:ConformanceWindowMode=1:IBC=0
const CROPPED: &[u8] = include_bytes!("../vvenc-cu.vvc");
const BUDGET: usize = 128 * 1024;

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

fn alongside(bytes: &[u8], budget: usize) -> Vec<Picture> {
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

// Generated independently with VTM 24.0 DecoderApp --TraceFile=blocks.stats
// --TraceRule=D_BLOCK_STATISTICS_ALL:poc>=0. Hash one byte per field in
// the order below for every non-empty luma PredMode record in decode order.
// VTM emits zero-area records for some local dual-tree chroma leaves.
// VTM omits MergeFlag on skip; §7.4.12.5 infers it as one. For each
// inter list append RefIdx, reference POC from the decoder log, then
// the two signed little-endian i32 MotionBuf components, or 0xff alone
// for an unused list.
fn compare_stats(pictures: &[Picture], expected: &str) {
    let mut hash = Sha256::new();
    for pic in pictures {
        let map = pic.block_map().unwrap();
        assert!(map.retained_bytes() <= BUDGET);
        let mut area = 0;
        for cu in map.units() {
            let r = cu.rect;
            assert_eq!(cu.slice_index, 0);
            assert_eq!(cu.ctu_address, r.x / map.ctu_size);
            area += r.width * r.height;
            for y in r.y..r.y + r.height {
                for x in r.x..r.x + r.width {
                    assert!(std::ptr::eq(map.at(x, y).unwrap(), cu));
                }
            }
            hash.update([
                pic.poc() as u8,
                r.x as u8,
                r.y as u8,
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
                let InterMotion::Translational(lists) = cu.motion else {
                    panic!("both fixtures have only translational inter CUs");
                };
                for slot in lists {
                    let Some(mv) = slot else {
                        hash.update([u8::MAX]);
                        continue;
                    };
                    let VvcReferenceSource::Picture { poc, .. } = mv.reference else {
                        panic!("these two sequences require coded references");
                    };
                    hash.update([mv.ref_idx, poc as u8]);
                    hash.update(mv.dx_16.to_le_bytes());
                    hash.update(mv.dy_16.to_le_bytes());
                }
            }
        }
        assert_eq!(area, map.coded_width * map.coded_height);
        assert!(map.at(map.coded_width, 0).is_none());
        assert!(map.at(0, map.coded_height).is_none());
        assert_eq!(
            pic.hash_checks().collect::<Vec<_>>(),
            [HashCheck::Compared {
                method: HashMethod::Md5,
                y: true,
                chroma: Some([true, true])
            }]
        );
    }
    assert_eq!(format!("{:x}", hash.finalize()), expected);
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
fn vtm_p_slices_follow_a_picture_with_private_alf_syntax() {
    let pictures = alongside(VTM, BUDGET);
    assert!(matches!(
        pictures[0].block_map(),
        Err(BlockMapError::Unsupported(_))
    ));
    compare_stats(
        &pictures[1..],
        "109dfe5b92e62f953248abf2407085c1883d1309a37d85c6114c27378f104c60",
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
        "8cfa72625a387a5ddcdef7b804fb8475778320ebc914ce78fc570ea4ae029b83",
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
    for picture in alongside(VVENC, BUDGET) {
        assert!(matches!(
            picture.block_map(),
            Err(BlockMapError::Unsupported(_))
        ));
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
