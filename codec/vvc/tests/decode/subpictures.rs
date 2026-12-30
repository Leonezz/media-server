//! VTM 24.0 synthetic 4:2:0 8-bit subpictures. SHA-256 from
//! DecoderApp, with unmodified slice data. The non-consecutive IDs
//! use the same two regions with SPS and slice ID bits remapped.
use super::*;
use codec_vvc::decode::UniPlane;

const IDS: &[u8] = include_bytes!("../vtm-subpic-id31.vvc");
const OPEN: &[u8] = include_bytes!("../vtm-subpic-open.vvc");
const VERTICAL: &[u8] = include_bytes!("../vtm-subpic-tb.vvc");

fn check_motion(
    bytes: &[u8],
    hash: &str,
    ids: [u16; 2],
    vertical: bool,
    clip: bool,
) -> Vec<Picture> {
    let pics = reference_output(bytes, 2, hash);
    for (au, pic) in assemble(bytes).iter().zip(&pics) {
        assert_eq!(
            au.slices()
                .iter()
                .map(|sh| sh.sh_subpic_id)
                .collect::<Vec<_>>(),
            ids.map(Some)
        );
        let map = pic.block_map().unwrap();
        blocks::check_index(map);
        for cu in map.units() {
            let position = if vertical { cu.rect.y } else { cu.rect.x };
            assert_eq!(cu.slice_index, (position / 64) as usize);
        }
    }
    let map = pics[1].block_map().unwrap();
    assert_eq!(map.units().len(), 2);
    // VTM MotionBuf: +/-4 samples at both sides of the boundary.
    let axes = |a, b| if vertical { (b, a) } else { (a, b) };
    for (side, delta) in [(63, 4), (64, -4)] {
        let (dx, dy) = if vertical {
            (0, delta * 16)
        } else {
            (delta * 16, 0)
        };
        assert_motion(&pics[1], axes(side, 32), 0, 0, [dx, dy]);
        for (component, plane) in [UniPlane::Luma, UniPlane::Cb, UniPlane::Cr]
            .into_iter()
            .enumerate()
        {
            let step = if component == 0 { 1 } else { 2 };
            let (x, y) = axes(side / step, 32 / step);
            let (sx, sy) = axes(((side as i32 + delta) as u32) / step, 32 / step);
            let source = if clip { (x, y) } else { (sx, sy) };
            let op = map.uni_at(plane, x, y).unwrap();
            let sample = op
                .predict(|tap| {
                    assert_eq!(tap.requested, (sx as i32, sy as i32));
                    assert_eq!(tap.at, source);
                    Some(pics[0].rows(component).nth(tap.at.1 as usize)?[tap.at.0 as usize])
                })
                .unwrap();
            assert_eq!(
                sample.value,
                pics[1].rows(component).nth(y as usize).unwrap()[x as usize]
            );
        }
    }
    pics
}

#[test]
fn mapped_ids_and_motion_clipping_are_independent_of_filter_permissions() {
    let closed = check_motion(
        IDS,
        "f4062639aef8b2313b95a9d38a0a79cbc40187b688994a62e5d3a7d7324a0437",
        [3, 1],
        false,
        true,
    );
    let open = check_motion(
        OPEN,
        "5cc19696d705adbaf53ccd4b6c2724740f44868312758f6cf0328d7a692a7a42",
        [0, 1],
        false,
        false,
    );
    assert_eq!(
        difference(&closed[1], &open[1]).into_iter().sum::<usize>(),
        758
    );
    let budget = closed[1].block_map().unwrap().retained_bytes();
    let unrestricted = open[1].block_map().unwrap().retained_bytes();
    assert!(budget >= unrestricted + 2 * size_of::<codec_vvc::decode::Rect>());
    let bounded = blocks::alongside(IDS, budget - 1);
    assert_eq!(bounded[1].block_map(), Err(BlockMapError::BudgetExceeded));
    let exact = blocks::alongside(IDS, budget);
    assert_eq!(exact[1].block_map(), closed[1].block_map());
    check_motion(
        VERTICAL,
        "d53473443a043672944568ea77b59e09f30d660c678e1b5d2eccb054b4502eb7",
        [0, 1],
        true,
        true,
    );
}

// VTM 24.0 MMVD skip, ±8/16 luma, no residual. Switching which
// subpicture is independent keeps both VCL NAL units byte-identical.
#[test]
fn fractional_prediction_clips_each_tap_only_on_the_independent_side() {
    let pictures = [
        reference_output(
            include_bytes!("../vtm-subpic-half-left.vvc"),
            2,
            "954d4fc44ca6e93f8b75f4360e1767c651d7dbd9fdd9ecc68737b6e23350b425",
        ),
        reference_output(
            include_bytes!("../vtm-subpic-half-right.vvc"),
            2,
            "39f12e33adbd22d736a4fc271a0782849a6a3271d2d48730d91491c824b70be7",
        ),
    ];
    assert_eq!(difference(&pictures[0][0], &pictures[1][0]), [0; 3]);
    assert_eq!(difference(&pictures[0][1], &pictures[1][1]), [436, 90, 90]);
    for (independent, pics) in pictures.iter().enumerate() {
        let map = pics[1].block_map().unwrap();
        for (component, plane) in [UniPlane::Luma, UniPlane::Cb, UniPlane::Cr]
            .into_iter()
            .enumerate()
        {
            let boundary = if component == 0 { 64 } else { 32 };
            let radius = if component == 0 { 4 } else { 2 };
            let src = pics[0].rows(component).next().unwrap();
            let dst = pics[1].rows(component).next().unwrap();
            for x in boundary - radius..boundary + radius {
                let right = x >= boundary;
                let start = x - radius + i32::from(!right);
                let mut count = 0;
                let prediction = map
                    .uni_at(plane, x as u32, 0)
                    .unwrap()
                    .predict(|tap| {
                        let requested = start + count;
                        count += 1;
                        let at = match (independent, right) {
                            (0, false) => requested.min(boundary - 1),
                            (1, true) => requested.max(boundary),
                            _ => requested,
                        };
                        assert_eq!(tap.requested, (requested, 0));
                        assert_eq!(tap.at, (at as u32, 0));
                        Some(src[at as usize])
                    })
                    .unwrap();
                assert_eq!(count, 2 * radius);
                assert_eq!(prediction.value, dst[x as usize]);
            }
        }
    }
}

fn difference(a: &Picture, b: &Picture) -> [usize; 3] {
    std::array::from_fn(|c| {
        a.rows(c)
            .flatten()
            .zip(b.rows(c).flatten())
            .filter(|(a, b)| a != b)
            .count()
    })
}

#[test]
fn deblocking_can_cross_the_subpicture_boundary_only_if_permitted() {
    let closed = reference_output(
        include_bytes!("../vtm-subpic-nofilter.vvc"),
        2,
        "f4742eb4564995e177104ea6d820d6998306699da4fd0d21625d4e281418fe39",
    );
    let open = reference_output(
        include_bytes!("../vtm-subpic-filtered.vvc"),
        2,
        "bd902a18f50c8eceabe60dffdd15b1860a0d1f335de2eb776aaf7c28cb6993a7",
    );
    // The second picture also predicts from the differently filtered first one.
    let expected = [[128, 64, 64], [448, 128, 128]];
    for ((a, b), differences) in closed.iter().zip(open.iter()).zip(expected) {
        let ma = a.block_map().unwrap();
        let mb = b.block_map().unwrap();
        assert_eq!(ma.units().len(), 2);
        assert_eq!(ma.units(), mb.units());
        assert_eq!(difference(a, b), differences);
    }
}

#[test]
fn single_region_and_reordered_wavefront_subpictures_keep_all_slice_indices() {
    let pics = reference_output(
        include_bytes!("../vtm-subpic-single.vvc"),
        2,
        "c0cb908f38ae82e90539810e6fedf7e6d8dc280911ffcf975a02765edd771c18",
    );
    for (pic, count) in pics.iter().zip([98, 1]) {
        let map = pic.block_map().unwrap();
        assert_eq!(map.units().len(), count);
        assert!(map.units().iter().all(|cu| cu.slice_index == 0));
    }
    // WPP, LMCS, SAO and ALF. Decoding order 0, 2, 1, 4, 3.
    let pics = reference_output(
        include_bytes!("../vtm-subpic-bwave5.vvc"),
        5,
        "83b056ce2126a9bd2400c6abdad9717ef1a5effb001de7be9f9268931e741406",
    );
    for (pic, count) in pics.iter().zip([224, 10, 12, 8, 14]) {
        let map = pic.block_map().unwrap();
        blocks::check_index(map);
        assert_eq!(map.units().len(), count);
        assert!(
            map.units()
                .iter()
                .all(|cu| cu.slice_index == (cu.rect.x / 64) as usize)
        );
    }
}
