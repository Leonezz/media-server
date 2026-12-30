//! VTM 24.0, actual dual-output and hidden-base OLSs with equal POCs.
use super::*;
use analyzer_core::ReferenceSource;
use analyzer_playback::model::{SpatialMotion, SpatialTranslation};

#[path = "../../../../codec/vvc/tests/support/layered_suffix.rs"]
mod suffix;

const GROUPED: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-grouped.vvc");
const ILRP: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-ilrp.vvc");
const CHAIN: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-ilrp-chain.vvc");
const CHAIN_MULTI: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-ilrp-chain-multi.vvc");
const MULTI_SBCOL: &[u8] =
    include_bytes!("../../../../codec/vvc/tests/vtm-ilrp-chain-multi-sbcol.vvc");
#[path = "../../../../codec/vvc/tests/support/layered_gpm.rs"]
mod gpm;
use gpm::{CHAIN_COL, scaled_gpm_chain, weighted_ciip_upper, weighted_gpm_upper};
const CHAIN_SBCOL: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-ilrp-chain-sbcol.vvc");
const CHAIN_AFFINE: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-ilrp-chain-affine.vvc");
const AFFINE_SHIFT: &[u8] =
    include_bytes!("../../../../codec/vvc/tests/vtm-ilrp-chain-affine-shift.vvc");
const AFFINE_LATER: &[u8] =
    include_bytes!("../../../../codec/vvc/tests/vtm-ilrp-chain-affine-later.vvc");
const AFFINE_PAIRS: &[u8] =
    include_bytes!("../../../../codec/vvc/tests/vtm-ilrp-chain-affine-pairs.vvc");
const AFFINE_INHERITED: &[u8] =
    include_bytes!("../../../../codec/vvc/tests/vtm-ilrp-chain-affine-inherited.vvc");
const AFFINE_ABOVE: &[u8] =
    include_bytes!("../../../../codec/vvc/tests/vtm-ilrp-chain-affine-above.vvc");
const AFFINE_PROJECTED: &[u8] =
    include_bytes!("../../../../codec/vvc/tests/vtm-ilrp-chain-affine-projected.vvc");
const CHAIN_TMVP: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-ilrp-chain-tmvp.vvc");
const CHAIN_LISTS: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-ilrp-chain-lists.vvc");
const SCALED_ILRP: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-scaled-ilrp.vvc");
const MIXED_ILRP: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-mixed-ilrp.vvc");
const TMVP_LOCAL: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-tmvp-local.vvc");
const TMVP_MIXED: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-tmvp-mixed.vvc");
const TMVP_SUBBLOCK: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-tmvp-subblock.vvc");
const TMVP_GRID: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-tmvp-grid.vvc");
const TMVP_SB_ILRP: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-tmvp-sb-ilrp.vvc");
const TMVP_SB_L0: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-tmvp-sb-l0.vvc");
const TMVP_SB_MER: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-tmvp-sb-mer.vvc");
const TMVP_SB_SPLIT: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-tmvp-sb-split.vvc");
const TMVP_SB_PRECISION: &[u8] =
    include_bytes!("../../../../codec/vvc/tests/vtm-tmvp-sb-precision.vvc");
const TMVP_SB_FOLLOW: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-tmvp-sb-follow.vvc");
const TMVP_SB_PROJECTION: &[u8] =
    include_bytes!("../../../../codec/vvc/tests/vtm-tmvp-sb-projection.vvc");
const TMVP_SB_QUARTER: &[u8] =
    include_bytes!("../../../../codec/vvc/tests/vtm-tmvp-sb-quarter.vvc");
const MMVD_ILRP: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-mmvd-ilrp.vvc");
const MMVD_MIXED: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-mmvd-mixed.vvc");
const MMVD_NATIVE: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-mmvd-native.vvc");
const MMVD_HISTORY: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-mmvd-history.vvc");
const MMVD_HPEL: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-mmvd-hpel.vvc");
const SPATIAL: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-spatial.vvc");

fn ended(data: &[u8]) -> Vec<u8> {
    let eob = VvcNalUnit::try_new(
        VvcNaluHeader::new(VvcNaluType::EobNut),
        tokio_util::bytes::Bytes::new(),
    )
    .unwrap();
    [data, &[0, 0, 0, 1], &eob.encode_to_vec().unwrap()].concat()
}

#[test]
fn each_output_is_selectable_in_the_middle_of_an_au_or_at_its_delayed_display() {
    for (data, expected) in [
        (
            GROUPED,
            [
                Some("45cb6628ff9f6cba68b907e7c29bf9df045ee182f20688570d05ce0c5e706ff8"),
                Some("d0b732ac9df9a799354c1d053e93e9019e352c106294dcfff925726f69f826ba"),
            ],
        ),
        (
            ILRP,
            [
                None,
                Some("3d07adade822a3a9654df8e64b4c389a8b4c4b66d80a16404a7105f5be6a7c33"),
            ],
        ),
        (
            SCALED_ILRP,
            [
                None,
                Some("169818df3d0d23f77e81c4e0329ca69721c3b40ffe400af16d5bae5b6e4001a7"),
            ],
        ),
    ] {
        let hidden_base = expected[0].is_none();
        let s = open("multi.vvc", ended(data));
        let frames = assemblies(&s).unwrap().frames();
        let graph = s.presentation();
        let mut cursor = playback().video();
        let mut hashes = [Sha256::new(), Sha256::new()];
        let mut images = Vec::new();
        let mut vectors = 0;
        for (i, assembly) in frames.iter().enumerate() {
            if expected[i % 2].is_none() {
                assert!(matches!(
                    select(&mut cursor, &s, i),
                    DecodeState::Undecodable { .. }
                ));
                images.push(None);
                continue;
            }
            let DecodeState::Ready(image) = select(&mut cursor, &s, i) else {
                panic!("PU {i} not ready")
            };
            assert!(image.picture_hash.as_ref().is_some_and(|h| h.is_verified()));
            let side = if data == SCALED_ILRP { 96 } else { 64 };
            assert_eq!((image.width(), image.height()), (side, side));
            assert_eq!(image.planes, ready(&mut playback().video(), &s, i));
            if i >= 2 || hidden_base {
                let map = image.blocks.as_ref().unwrap();
                for cu in map.coding_units().unwrap().visible() {
                    assert_eq!(cu.unit_id, SubUnitId(assembly.coded.start as u32));
                    if let SpatialMotion::Translational(list) = cu.motion {
                        for mv in list.into_iter().flatten() {
                            let ReferenceSource::Coded(id) = mv.source else {
                                panic!()
                            };
                            if hidden_base {
                                assert_eq!(id, frames[i - 1].record);
                                assert_eq!(mv.poc, (i / 2) as i32);
                            } else {
                                assert!(
                                    frames
                                        .iter()
                                        .take(i)
                                        .enumerate()
                                        .any(|(n, f)| n % 2 == i % 2 && f.record == id)
                                );
                            }
                            vectors += 1;
                        }
                    }
                }
            }
            for plane in image.planes.as_u16().unwrap() {
                for sample in plane {
                    hashes[i % 2].update(sample.to_le_bytes());
                }
            }
            images.push(Some(image.planes));
        }
        assert!(vectors > 0);
        for (hash, expected) in hashes.into_iter().zip(expected) {
            if let Some(expected) = expected {
                assert_eq!(format!("{:x}", hash.finalize()), expected);
            }
        }
        for i in [5, 1, 3, 1, 5] {
            assert_eq!(Some(ready(&mut cursor, &s, i)), images[i]);
        }
        let final_record = frames.last().unwrap().record;
        assert_eq!(graph.displays().len(), images.iter().flatten().count());
        assert!(cursor.supports_thumbnail(&s, final_record));
        let DecodeState::Ready(thumbnail) = cursor.decode_thumbnail(&s, final_record, || false)
        else {
            panic!("missing final layered thumbnail");
        };
        assert!(thumbnail.blocks.is_none() && thumbnail.picture_hash.is_none());
        assert_eq!(Some(thumbnail.planes), images[5]);
        for event in graph.displays().iter() {
            let i = event.target.unwrap().0 as usize;
            let state = cursor.decode_selection(
                &s,
                final_record,
                VideoSelection::Display(event.id),
                || false,
            );
            let DecodeState::Ready(image) = state else {
                panic!("display {i} failed: {state:?}")
            };
            assert_eq!(Some(image.planes), images[i]);
            assert!(s.display_time(event.id).is_none());
        }
    }
}

#[test]
fn a_chain_replays_both_outputs_with_their_own_motion_sources() {
    for data in [
        CHAIN,
        CHAIN_MULTI,
        CHAIN_TMVP,
        CHAIN_LISTS,
        CHAIN_COL,
        CHAIN_SBCOL,
        CHAIN_AFFINE,
        AFFINE_SHIFT,
        AFFINE_LATER,
        AFFINE_PAIRS,
        AFFINE_INHERITED,
        AFFINE_ABOVE,
        AFFINE_PROJECTED,
    ] {
        replay_chain(data);
    }
}

fn replay_chain(data: &[u8]) {
    let session = open("chain.vvc", ended(data));
    let frames = assemblies(&session).unwrap().frames();
    let mut cursor = playback().video();
    let mut images = Vec::new();
    for i in [1, 2, 4, 5, 7, 8] {
        let DecodeState::Ready(image) = select(&mut cursor, &session, i) else {
            panic!("PU {i} not ready")
        };
        assert!(image.picture_hash.as_ref().is_some_and(|h| h.is_verified()));
        assert_eq!(image.planes, ready(&mut playback().video(), &session, i));
        let map = image.blocks.as_ref().unwrap();
        let refs = session.picture_references(frames[i].record).unwrap();
        let mut vectors = 0;
        let mut check = |list: [Option<SpatialTranslation>; 2]| {
            for (l, mv) in list.into_iter().enumerate() {
                let Some(mv) = mv else { continue };
                let source = refs.slices[0].lists[l][usize::from(mv.slot)].unwrap();
                assert_eq!(mv.source, ReferenceSource::Coded(source));
                let local = i >= 3 && source == frames[i - 3].record;
                if data == CHAIN_MULTI && i % 3 == 2 {
                    assert_eq!(source, frames[i - 2 + usize::from(mv.slot)].record);
                } else if (data != CHAIN_TMVP && data != CHAIN_LISTS) || !local {
                    assert_eq!(source, frames[i - 1].record);
                }
                assert_eq!(mv.poc, (i / 3) as i32 - i32::from(local));
                vectors += 1;
            }
        };
        let units = map.coding_units().unwrap();
        let mut affine_cells = 0;
        for cu in units.visible() {
            assert_eq!(cu.unit_id, SubUnitId(frames[i].coded.start as u32));
            match cu.motion {
                SpatialMotion::Translational(list) => check(list),
                SpatialMotion::Subblock => {
                    let r = cu.coded_rect;
                    for y in (r.y..r.y + r.height).step_by(4) {
                        for x in (r.x..r.x + r.width).step_by(4) {
                            let cell = units.subblock_at(x, y).unwrap();
                            assert_eq!(cell.unit_id, cu.unit_id);
                            let vertical = match (data, i, r.x, r.y) {
                                (CHAIN_AFFINE, 2, 44, 32) => Some([30, 42]),
                                (AFFINE_SHIFT, 2, 8, 48) => Some([-88, -72]),
                                _ => None,
                            };
                            if let Some(dy) = vertical {
                                assert!(cu.skip && cu.merge);
                                let vector = SpatialTranslation {
                                    source: ReferenceSource::Coded(frames[1].record),
                                    poc: 0,
                                    slot: 0,
                                    dx_16: 0,
                                    dy_16: dy[((x - r.x) / 4) as usize],
                                };
                                assert_eq!(cell.vectors, [Some(vector), None]);
                                affine_cells += 1;
                            } else if i == 2
                                && matches!(
                                    data,
                                    AFFINE_INHERITED | AFFINE_ABOVE | AFFINE_PROJECTED
                                )
                            {
                                // Check each coded CU and both slots, including an
                                // affine merge immediately below a native SbCol.
                                let first = match (data, r.x, r.y) {
                                    (AFFINE_ABOVE, 32, 0) => [Some((76, 4)); 2],
                                    (AFFINE_ABOVE, 32, 8) => [Some((60, 4)); 2],
                                    (AFFINE_ABOVE, 32, 16) => [Some((44, 4)); 2],
                                    (AFFINE_ABOVE, 48, 16) => [Some((42, 54)), None],
                                    (AFFINE_INHERITED, _, 56) | (AFFINE_PROJECTED, 32, 32) => {
                                        [Some((16, 0)); 2]
                                    }
                                    (AFFINE_PROJECTED, 40, 8) => [Some((-92, -4)), None],
                                    (AFFINE_PROJECTED, 40, 16) => [Some((-72, -8)), None],
                                    (AFFINE_PROJECTED, 56, 16) => [Some((-72, -56)), None],
                                    (AFFINE_PROJECTED, 32, 48) => [Some((36, 20)), None],
                                    (AFFINE_PROJECTED, 16, 52) => [Some((56, 88)), None],
                                    _ => [Some((0, 0)); 2],
                                };
                                assert_eq!(
                                    cell.vectors.map(|v| v.is_some()),
                                    first.map(|v| v.is_some())
                                );
                                if (x, y) == (r.x, r.y) {
                                    assert_eq!(
                                        cell.vectors.map(|v| v.map(|m| (m.dx_16, m.dy_16))),
                                        first
                                    );
                                }
                                affine_cells += 1;
                            } else if matches!(
                                (data, i, r.x, r.y),
                                (AFFINE_PAIRS, 2, 40, 16)
                                    | (AFFINE_PAIRS, 2, 16, 36)
                                    | (AFFINE_LATER, 5 | 8, 0, 0)
                            ) {
                                let [Some(mv), None] = cell.vectors else {
                                    panic!("expected one L0 affine predictor")
                                };
                                assert_eq!((cu.skip, cu.merge), (i == 2, i == 2));
                                assert_eq!(mv.slot, 0);
                                if (x, y) == (r.x, r.y) {
                                    let first = match r.x {
                                        40 => (-72, -8),
                                        16 => (8, 72),
                                        _ => (0, -98),
                                    };
                                    assert_eq!((mv.dx_16, mv.dy_16), first);
                                }
                                affine_cells += 1;
                            } else {
                                assert!(cell.vectors.iter().all(Option::is_some));
                            }
                            check(cell.vectors);
                        }
                    }
                }
                SpatialMotion::Geometric | SpatialMotion::NotInter => {}
            }
        }
        assert!(vectors > 0);
        assert_eq!(
            affine_cells,
            match (data, i) {
                (CHAIN_AFFINE, 2) => 4,
                (AFFINE_SHIFT | AFFINE_PAIRS, 2) => 8,
                (AFFINE_LATER, 5 | 8) => 256,
                (AFFINE_INHERITED, 2) => 96,
                (AFFINE_ABOVE, 2) => 152,
                (AFFINE_PROJECTED, 2) => 32,
                _ => 0,
            }
        );
        if data == CHAIN_MULTI && i % 3 == 2 {
            // Both layers are at the current POC. Check the actual slot,
            // source record and MV after resolving the original lists.
            let motion = |x, y| units.at(x, y).unwrap().motion;
            let vector = |slot: u8, dx_16, dy_16| {
                Some(SpatialTranslation {
                    slot,
                    source: ReferenceSource::Coded(frames[i - 2 + usize::from(slot)].record),
                    poc: (i / 3) as i32,
                    dx_16,
                    dy_16,
                })
            };
            let uni = |slot, dx, dy| SpatialMotion::Translational([vector(slot, dx, dy), None]);
            match i {
                2 => assert_eq!(
                    motion(0, 0),
                    SpatialMotion::Translational([vector(1, 0, 0); 2])
                ),
                5 => {
                    assert_eq!(motion(0, 0), uni(0, 32, -16));
                    assert_eq!(motion(16, 0), SpatialMotion::Geometric);
                    assert_eq!(motion(0, 32), uni(1, 16, 0));
                }
                8 => {
                    assert_eq!(motion(0, 0), uni(1, 16, 0));
                    assert_eq!(motion(32, 0), uni(0, 32, 0));
                }
                _ => unreachable!(),
            }
        }
        if data == CHAIN_SBCOL && i % 3 == 2 {
            for (x, y, dx) in [(48, 32, -5), (32, 48, 9)] {
                let cell = units.subblock_at(x, y).unwrap();
                assert_eq!(cell.vectors.map(|v| v.unwrap().dx_16), [dx; 2]);
            }
        }
        if data == CHAIN_COL && (i == 2 || i == 8) {
            let pos = if i == 2 { (24, 0) } else { (0, 16) };
            assert!(
                units
                    .visible()
                    .any(|cu| cu.motion == SpatialMotion::Geometric
                        && (cu.coded_rect.x, cu.coded_rect.y) == pos)
            );
        }
        // VTM D_BLOCK_STATISTICS_ALL. The middle layer supplies ColPic
        // at all three POCs. At POC 1 only the same-layer STRP survives,
        // then at POC 2 only the ILRP in the opposite list survives.
        if data == CHAIN_LISTS && i % 3 == 2 {
            let (pos, dx, sources) = match i {
                2 => ((12, 0), 16, [Some(1), Some(1)]),
                5 => ((0, 0), 48, [Some(2), None]),
                8 => ((32, 16), 16, [None, Some(7)]),
                _ => unreachable!(),
            };
            let cu = map
                .coding_units()
                .unwrap()
                .visible()
                .find(|cu| (cu.coded_rect.x, cu.coded_rect.y) == pos)
                .unwrap();
            let SpatialMotion::Translational(motion) = cu.motion else {
                panic!()
            };
            assert_eq!(
                motion.map(|mv| mv.map(|m| (m.source, m.slot, m.dx_16, m.dy_16))),
                sources.map(|id| id.map(|j| (ReferenceSource::Coded(frames[j].record), 0, dx, 0)))
            );
        }
        images.push(image.planes);
    }
    if matches!(data, CHAIN_MULTI | AFFINE_PROJECTED) {
        let clean = without_hashes(data);
        let unverified = open("no-hash.vvc", ended(&clean));
        let mut replay = playback().video();
        for (i, expected) in [1, 2, 4, 5, 7, 8].into_iter().zip(&images).rev() {
            let DecodeState::Ready(image) = select(&mut replay, &unverified, i) else {
                panic!("missing PU {i} without DPH")
            };
            assert!(image.picture_hash.is_none());
            assert_eq!(&image.planes, expected);
        }
    }
    let graph = session.presentation();
    let events = graph.displays();
    assert_eq!(events.len(), images.len());
    for (i, (event, expected)) in events.iter().zip(images).enumerate().rev() {
        let record = graph.action(event.trigger).unwrap().record;
        // The first pair is bumped by the middle PU. EOB drains the rest.
        assert_eq!(record, frames[if i < 2 { 7 } else { 8 }].record);
        for reader in [&mut cursor, &mut playback().video()] {
            let DecodeState::Ready(image) = reader.decode_selection(
                &session,
                record,
                VideoSelection::Display(event.id),
                || false,
            ) else {
                panic!("missing delayed output {i}")
            };
            assert!(image.picture_hash.as_ref().is_some_and(|h| h.is_verified()));
            assert_eq!(image.planes, expected);
        }
    }
}

fn without_hashes(data: &[u8]) -> Vec<u8> {
    let mut clean = data.to_vec();
    let annex = VvcAnnexB::decode_exact(data).unwrap();
    for unit in annex.units().iter().rev() {
        if unit.nal.header().nal_unit_type == VvcNaluType::SuffixSeiNut {
            clean.drain(unit.packet.clone());
        }
    }
    clean
}

#[test]
fn native_sbcol_replay_preserves_both_lists_and_each_subblock() {
    let s = open("sbcol.vvc", ended(MULTI_SBCOL));
    let frames = assemblies(&s).unwrap().frames();
    let mut cursor = playback().video();
    let expected = ready(&mut cursor, &s, 5);
    let _ = ready(&mut cursor, &s, 1);
    let DecodeState::Ready(image) = select(&mut cursor, &s, 5) else {
        panic!("missing upper PU after rewind")
    };
    assert!(image.picture_hash.is_none());
    assert_eq!(image.planes, expected);
    let units = image.blocks.as_ref().unwrap().coding_units().unwrap();
    // The collocated picture references a different POC. Both current
    // lists still point to the hidden layer at this AU's own POC.
    for (y, dx_16) in [(48, -64), (56, 64)] {
        let cell = units.subblock_at(0, y).unwrap();
        assert_eq!(
            cell.vectors,
            [Some(SpatialTranslation {
                source: ReferenceSource::Coded(frames[3].record),
                poc: 1,
                slot: 0,
                dx_16,
                dy_16: 0,
            }); 2]
        );
    }
}

#[test]
fn a_resampled_base_replays_sbcol_then_affine_merge_from_the_middle_record() {
    let mut shifted = AFFINE_PROJECTED.to_vec();
    shifted.splice(152..=152, [0x0a, 0x9e]);
    let mut scaled = AFFINE_PROJECTED.to_vec();
    scaled[152..160].copy_from_slice(&[0x0a, 0xba, 0xe0, 0x47, 0xb2, 0x16, 0x59, 0x62]);
    for data in [shifted, scaled] {
        replay_resampled_colpic(&data);
    }
}

fn replay_resampled_colpic(data: &[u8]) {
    let s = open("resampled.vvc", ended(&without_hashes(data)));
    let frames = assemblies(&s).unwrap().frames();
    let mut cursor = playback().video();
    let last = ready(&mut cursor, &s, 8);
    let DecodeState::Ready(image) = select(&mut cursor, &s, 2) else {
        panic!("missing upper PU after rewind")
    };
    assert!(image.picture_hash.is_none());
    let units = image.blocks.as_ref().unwrap().coding_units().unwrap();
    let mv = |dx_16, dy_16| {
        Some(SpatialTranslation {
            source: ReferenceSource::Coded(frames[1].record),
            poc: 0,
            slot: 0,
            dx_16,
            dy_16,
        })
    };
    assert_eq!(units.subblock_at(32, 32).unwrap().vectors, [mv(16, 0); 2]);
    assert_eq!(
        units.subblock_at(32, 48).unwrap().vectors,
        [mv(36, 20), None]
    );
    assert_eq!(ready(&mut cursor, &s, 8), last);
}

#[test]
fn a_resampled_gpm_colpic_replays_the_middle_record_and_both_sbcol_lists() {
    let mut data = scaled_gpm_chain();
    let clean = without_hashes(&data);
    let s = open("gpm.vvc", ended(&clean));
    let frames = assemblies(&s).unwrap().frames();
    let mut cursor = playback().video();
    let last = ready(&mut cursor, &s, 8);
    let DecodeState::Ready(middle) = select(&mut cursor, &s, 4) else {
        panic!("missing middle PU after rewind")
    };
    let units = middle.blocks.as_ref().unwrap().coding_units().unwrap();
    assert_eq!(units.at(0, 32).unwrap().motion, SpatialMotion::Geometric);
    let DecodeState::Ready(upper) = select(&mut cursor, &s, 5) else {
        panic!("missing dependent PU")
    };
    assert!(middle.picture_hash.is_none() && upper.picture_hash.is_none());
    let units = upper.blocks.as_ref().unwrap().coding_units().unwrap();
    for (x, dx_16) in [(0, -16), (32, 16)] {
        assert_eq!(
            units.subblock_at(x, 32).unwrap().vectors,
            [Some(SpatialTranslation {
                source: ReferenceSource::Coded(frames[4].record),
                poc: 1,
                slot: 0,
                dx_16,
                dy_16: 0,
            }); 2]
        );
    }
    assert_eq!(ready(&mut cursor, &s, 8), last);

    data.remove(815); // Last CABAC byte of layer 2 at POC 1.
    let broken = open(
        "damaged-gpm.vvc",
        ended(&[without_hashes(&data), clean].concat()),
    );
    let frames = assemblies(&broken).unwrap().frames();
    for i in [5, 4, 8] {
        let DecodeState::Undecodable { missing_prereq, .. } = select(&mut cursor, &broken, i)
        else {
            panic!("PU {i} accepted a damaged ColPic")
        };
        assert_eq!(missing_prereq.frame_id(), frames[4].record);
        assert_eq!(missing_prereq.stage(), "picture.decode");
    }
    assert_eq!(ready(&mut cursor, &broken, 17), last);
}

fn scaled_affine_pairs() -> Vec<u8> {
    let mut data = AFFINE_PAIRS.to_vec();
    data.splice(
        152..160,
        [0x0a, 0xba, 0xe0, 0x31, 0xec, 0x85, 0x96, 0x58, 0x80],
    );
    data
}

#[test]
fn resampled_affine_padding_replays_the_base_and_middle_motion_sources() {
    let s = open(
        "padding.vvc",
        ended(&without_hashes(&scaled_affine_pairs())),
    );
    let frames = assemblies(&s).unwrap().frames();
    let mut cursor = playback().video();
    let last = ready(&mut cursor, &s, 8);
    for (i, x, y, dx_16, dy_16) in [(1, 16, 0, 0, 0), (2, 40, 16, -72, -8)] {
        let DecodeState::Ready(image) = select(&mut cursor, &s, i) else {
            panic!("missing affine PU {i}")
        };
        assert!(image.picture_hash.is_none());
        let units = image.blocks.as_ref().unwrap().coding_units().unwrap();
        let cu = units.at(x, y).unwrap();
        assert_eq!(cu.motion, SpatialMotion::Subblock);
        assert!(cu.merge);
        let mv = Some(SpatialTranslation {
            source: ReferenceSource::Coded(frames[i - 1].record),
            poc: 0,
            slot: 0,
            dx_16,
            dy_16,
        });
        assert_eq!(
            units.subblock_at(x, y).unwrap().vectors,
            [mv, if i == 1 { mv } else { None }]
        );
    }
    assert_eq!(ready(&mut cursor, &s, 8), last);
}

#[test]
fn scaled_affine_const6_replays_each_luma_cell_from_the_same_middle_record() {
    // Recode the three upper headers without TMVP. The 62×64
    // scaling window belongs to layer 3, so its affine motion is resampled.
    let mut data = AFFINE_PAIRS.to_vec();
    data[652..657].copy_from_slice(&[0x68, 0xb2, 0xd6, 0x1f, 0xe0]);
    for start in [1143, 1462] {
        data[start..start + 4].copy_from_slice(&[0xd1, 0x2b, 0x59, 0x78]);
    }
    data.splice(
        619..627,
        [0x0a, 0xba, 0xe0, 0x31, 0xec, 0x85, 0x96, 0x58, 0x80],
    );
    let s = open("const6.vvc", ended(&without_hashes(&data)));
    let frames = assemblies(&s).unwrap().frames();
    let mut cursor = playback().video();
    let last = ready(&mut cursor, &s, 8);
    let DecodeState::Ready(image) = select(&mut cursor, &s, 2) else {
        panic!("missing resampled upper affine PU")
    };
    assert!(image.picture_hash.is_none());
    let units = image.blocks.as_ref().unwrap().coding_units().unwrap();
    assert_eq!(units.at(16, 36).unwrap().motion, SpatialMotion::Subblock);
    for (x, y, dx_16, dy_16) in [
        (16, 36, 8, 72),
        (20, 36, 8, 56),
        (16, 40, 24, 72),
        (20, 40, 24, 56),
    ] {
        let mv = SpatialTranslation {
            source: ReferenceSource::Coded(frames[1].record),
            poc: 0,
            slot: 0,
            dx_16,
            dy_16,
        };
        assert_eq!(units.subblock_at(x, y).unwrap().vectors, [Some(mv), None]);
    }
    assert_eq!(ready(&mut cursor, &s, 8), last);
}

#[test]
fn scaled_inherited_affine_keeps_the_original_middle_record_across_two_cus() {
    // The VTM 24.0 upper layer has no TMVP and a 62×64 scaling window.
    // Re-encode just the final two affine indices to inherit B0 then A1.
    let mut above = AFFINE_ABOVE.to_vec();
    above[707..712].copy_from_slice(&[0x68, 0x92, 0xd6, 0x1f, 0xe0]);
    for start in [1151, 1502] {
        above[start..start + 4].copy_from_slice(&[0xd1, 0x2b, 0x5b, 0xe0]);
    }
    above[674..682].copy_from_slice(&[0x0a, 0xba, 0xe0, 0x47, 0xb2, 0x16, 0x59, 0x62]);
    above[820..823].copy_from_slice(&[0x64, 0x1d, 0xe8]);
    let plain = open("inherited.vvc", ended(&without_hashes(&above)));
    let mut cursor = playback().video();
    let unweighted = ready(&mut cursor, &plain, 2);
    // Non-default luma and chroma weights change the samples while
    // keeping the same original control points and motion references.
    above[657] = 0x55;
    above[676] = 0xe4;
    for start in [1504, 1153] {
        above.splice(
            start..start + 2,
            [
                0x59, 0xbd, 0x84, 0x90, 0x19, 0x98, 0x17, 0x72, 0x07, 0xd8, 0x19, 0x50, 0x1c, 0xbe,
            ],
        );
    }
    above.splice(
        710..712,
        [
            0x6f, 0x61, 0x24, 0x06, 0x66, 0x05, 0xdc, 0x81, 0xf6, 0x06, 0x54, 0x07, 0x21, 0xfe,
        ],
    );
    let s = open("weighted.vvc", ended(&without_hashes(&above)));
    let frames = assemblies(&s).unwrap().frames();
    let last = ready(&mut cursor, &s, 8);
    let DecodeState::Ready(image) = select(&mut cursor, &s, 2) else {
        panic!("missing resampled inherited affine PU")
    };
    assert!(image.picture_hash.is_none());
    assert_ne!(image.planes, unweighted);
    assert_eq!(image.planes, ready(&mut playback().video(), &s, 2));
    let units = image.blocks.as_ref().unwrap().coding_units().unwrap();
    for (x, y, dx_16, dy_16) in [(0, 32, 192, -98), (32, 32, 48, -114), (60, 60, -64, -254)] {
        assert_eq!(units.at(x, y).unwrap().motion, SpatialMotion::Subblock);
        let mv = SpatialTranslation {
            source: ReferenceSource::Coded(frames[1].record),
            poc: 0,
            slot: 0,
            dx_16,
            dy_16,
        };
        assert_eq!(units.subblock_at(x, y).unwrap().vectors, [Some(mv), None]);
    }
    assert_eq!(ready(&mut cursor, &s, 8), last);
}

#[test]
fn scaled_affine_amvp_replays_l1_then_two_distinct_vectors_from_the_same_picture() {
    // Disable upper TMVP and use a 62×64 scaling window.
    let mut data = AFFINE_LATER.to_vec();
    data[608..613].copy_from_slice(&[0x68, 0x92, 0xd6, 0x1f, 0xe0]);
    for start in [941, 1240] {
        data[start..start + 4].copy_from_slice(&[0xd1, 0x2b, 0x58, 0xde]);
    }
    data.splice(
        575..583,
        [0x0a, 0xba, 0xe0, 0x16, 0x7b, 0x21, 0x65, 0x96, 0x20],
    );
    // VTM 24.0 BinEncoder_Std, B slices, QP 40. Enable affine
    // AMVR. At POC 1 code L1 in sixteenths. At POC 2 code bi in
    // whole samples, zero L1 MVD and bcw_idx 4. Keep the residual.
    data[561] = 0xf9;
    data.splice(1245..1252, [0x3a, 0x68, 0x06, 0x36, 0x82, 0x22, 0x15, 0x74]);
    data.splice(
        946..954,
        [0x22, 0xc9, 0x4b, 0xf2, 0xbf, 0x9e, 0x76, 0x83, 0xd0],
    );
    let s = open("affine-amvp.vvc", ended(&without_hashes(&data)));
    let frames = assemblies(&s).unwrap().frames();
    let mut cursor = playback().video();
    let last = ready(&mut cursor, &s, 8);
    for (i, poc, expected) in [(5, 1, [None, Some(20)]), (8, 2, [Some(328), Some(0)])] {
        let DecodeState::Ready(image) = select(&mut cursor, &s, i) else {
            panic!("missing resampled affine AMVP at PU {i}")
        };
        assert!(image.picture_hash.is_none());
        let units = image.blocks.as_ref().unwrap().coding_units().unwrap();
        assert_eq!(units.at(60, 60).unwrap().motion, SpatialMotion::Subblock);
        let vectors = expected.map(|dy| {
            dy.map(|dy_16| SpatialTranslation {
                source: ReferenceSource::Coded(frames[i - 1].record),
                poc,
                slot: 0,
                dx_16: 0,
                dy_16,
            })
        });
        assert_eq!(units.subblock_at(60, 60).unwrap().vectors, vectors);
    }
    assert_eq!(ready(&mut cursor, &s, 8), last);
}

fn replay_weighted_upper(
    data: &[u8],
    expected: &str,
    mut check: impl FnMut(usize, [FrameId; 2], Option<FrameId>, &dyn analyzer_playback::CodingUnits),
) {
    let s = open("weighted.vvc", ended(&without_hashes(data)));
    let frames = assemblies(&s).unwrap().frames();
    let mut cursor = playback().video();
    assert!(matches!(frames.len(), 3 | 9 | 12 | 15));
    let last_index = frames.len() - 1;
    let last = ready(&mut cursor, &s, last_index);
    let mut hash = Sha256::new();
    for i in (2..=last_index).step_by(3) {
        let DecodeState::Ready(image) = select(&mut cursor, &s, i) else {
            panic!("missing weighted upper PU {i}")
        };
        assert!(image.picture_hash.is_none());
        assert_eq!(image.planes, ready(&mut playback().video(), &s, i));
        for plane in image.planes.as_u16().unwrap() {
            for sample in plane {
                hash.update(sample.to_le_bytes());
            }
        }
        let units = image.blocks.as_ref().unwrap().coding_units().unwrap();
        check(
            i,
            [frames[i - 2].record, frames[i - 1].record],
            i.checked_sub(3).map(|j| frames[j].record),
            units,
        );
    }
    assert_eq!(format!("{:x}", hash.finalize()), expected);
    assert_eq!(ready(&mut cursor, &s, last_index), last);
}

#[test]
fn weighted_gpm_replays_the_upper_picture_with_its_original_merge_sources() {
    replay_weighted_upper(
        &weighted_gpm_upper(true),
        "b6d2a3c029d21dd4c626beb70ff13b0d8d9010e4afbc60e009610e3111458758",
        |i, [_, source], _, units| {
            if i == 5 {
                return;
            }
            let (x, y, after, dx) = if i == 2 {
                (24, 0, 40, [8, 0])
            } else {
                (0, 16, 48, [-32, -32])
            };
            assert_eq!(units.at(x, y).unwrap().motion, SpatialMotion::Geometric);
            let pair = dx.map(|dx_16| {
                Some(SpatialTranslation {
                    source: ReferenceSource::Coded(source),
                    poc: (i / 3) as i32,
                    slot: 0,
                    dx_16,
                    dy_16: 0,
                })
            });
            assert_eq!(
                units.at(0, after).unwrap().motion,
                SpatialMotion::Translational(pair)
            );
        },
    );
}

#[test]
fn resampled_ciip_replays_the_original_merge_and_inherited_affine_source() {
    replay_weighted_upper(
        &weighted_ciip_upper(true),
        "797cf34c4c6c004a2981c21722bc503826009dc79c67225cdd21155b8c4b0aee",
        |i, [_, source], _, units| {
            if i != 2 {
                return;
            }
            let pair = [
                Some(SpatialTranslation {
                    source: ReferenceSource::Coded(source),
                    poc: 0,
                    slot: 0,
                    dx_16: 16,
                    dy_16: 0,
                }),
                None,
            ];
            let ciip = units.at(24, 0).unwrap();
            assert!(ciip.merge && !ciip.skip);
            assert_eq!(ciip.motion, SpatialMotion::Translational(pair));
            assert_eq!(units.subblock_at(32, 0).unwrap().vectors, pair);
        },
    );
}

#[test]
fn mixed_spatial_ciip_replays_the_scaled_base_and_previous_upper() {
    replay_weighted_upper(
        &gpm::mixed_spatial_ciip_upper(),
        gpm::MIXED_SPATIAL_CIIP_HASH,
        |i, [base, _], previous, units| {
            if i == 5 {
                let pair = [
                    spatial_vector(base, 1, 0, 16, 0),
                    spatial_vector(previous.unwrap(), 0, 0, 0, 0),
                ];
                let ciip = units.at(24, 0).unwrap();
                assert!(ciip.merge && !ciip.skip);
                assert_eq!(ciip.motion, SpatialMotion::Translational(pair));
                assert_eq!(units.subblock_at(32, 0).unwrap().vectors, pair);
            } else if i == 8 {
                assert_eq!(units.at(0, 16).unwrap().motion, SpatialMotion::Geometric);
            }
        },
    );
}

#[test]
fn mixed_temporal_ciip_replays_the_selected_merge_sources() {
    for (temporal, hash) in gpm::MIXED_TEMPORAL_CIIP_VTM {
        replay_weighted_upper(
            &gpm::mixed_temporal_ciip_upper(temporal),
            hash,
            |i, [base, _], previous, units| {
                if i == 5 {
                    let left = [
                        spatial_vector(base, 1, 0, 0, 32),
                        spatial_vector(previous.unwrap(), 0, 0, 0, 0),
                    ];
                    let selected = if temporal {
                        [spatial_vector(base, 1, 0, -24, 28), None]
                    } else {
                        left
                    };
                    assert_eq!(
                        units.at(20, 0).unwrap().motion,
                        SpatialMotion::Translational(left)
                    );
                    for x in [24, 32] {
                        let cu = units.at(x, 0).unwrap();
                        assert!(cu.merge && !cu.skip);
                        assert_eq!(cu.motion, SpatialMotion::Translational(selected));
                    }
                } else if i == 8 {
                    assert_eq!(units.at(0, 16).unwrap().motion, SpatialMotion::Geometric);
                }
            },
        );
    }
}

#[test]
fn mixed_sbcol_replays_only_the_selected_layers_after_ciip() {
    replay_weighted_upper(
        &gpm::mixed_sbcol_upper(),
        gpm::MIXED_SBCOL_HASH,
        |i, [base, _], _, units| {
            if i == 5 {
                assert_eq!(units.at(32, 0).unwrap().motion, SpatialMotion::Subblock);
                for (x, y) in [(32, 0), (60, 28)] {
                    assert_eq!(
                        units.subblock_at(x, y).unwrap().vectors,
                        [spatial_vector(base, 1, 0, -24, 28), None]
                    );
                }
            } else if i == 8 {
                assert_eq!(units.at(0, 16).unwrap().motion, SpatialMotion::Geometric);
            }
        },
    );
    replay_weighted_upper(
        &gpm::displaced_sbcol_upper(),
        gpm::DISPLACED_SBCOL_HASH,
        |i, [base, _], previous, units| {
            if i == 8 {
                assert_eq!(units.at(32, 0).unwrap().motion, SpatialMotion::Subblock);
                for (x, y, dx, dy) in [
                    (32, 0, -2, -10),
                    (40, 8, 6, -18),
                    (52, 28, 22, -26),
                    (60, 28, 24, -28),
                ] {
                    assert_eq!(
                        units.subblock_at(x, y).unwrap().vectors,
                        [
                            spatial_vector(previous.unwrap(), 1, 0, dx, dy),
                            spatial_vector(base, 2, 0, -dx, -dy)
                        ]
                    );
                }
            }
        },
    );
}

#[test]
fn mixed_affine_replay_keeps_both_sources_when_prof_changes() {
    for disabled in [true, false] {
        replay_weighted_upper(
            &gpm::inherited_mixed_upper(disabled),
            gpm::INHERITED_MIXED_HASHES[usize::from(!disabled)],
            |i, [base, _], previous, units| {
                if i == 5 {
                    let affine = units.at(32, 0).unwrap();
                    assert!(affine.merge && affine.skip);
                    assert_eq!(affine.motion, SpatialMotion::Subblock);
                    for (x, y, dx, dy) in [(32, 0, -2, -34), (56, 16, 14, -58), (60, 28, 26, -62)] {
                        assert_eq!(
                            units.subblock_at(x, y).unwrap().vectors,
                            [
                                spatial_vector(previous.unwrap(), 0, 0, dx, dy),
                                spatial_vector(base, 1, 0, -dx, -dy)
                            ]
                        );
                    }
                } else if i == 8 {
                    assert_eq!(units.at(0, 16).unwrap().motion, SpatialMotion::Geometric);
                }
            },
        );
    }
}

#[test]
fn mixed_const4_replays_the_native_and_scaled_sources_after_temporal_selection() {
    replay_weighted_upper(
        &gpm::mixed_const4_upper(false),
        gpm::MIXED_CONST4_HASHES[1],
        |i, [base, _], previous, units| {
            if i == 8 {
                let cu = units.at(16, 16).unwrap();
                assert!(cu.skip && cu.merge);
                assert_eq!(cu.motion, SpatialMotion::Subblock);
                for (x, y, dx, dy) in [(16, 16, 3, -7), (20, 24, 12, -16), (28, 28, 21, -25)] {
                    assert_eq!(
                        units.subblock_at(x, y).unwrap().vectors,
                        [
                            spatial_vector(previous.unwrap(), 1, 0, dx, dy),
                            spatial_vector(base, 2, 0, -dx, -dy)
                        ]
                    );
                }
            }
        },
    );
}

#[test]
fn native_sbcol_replay_uses_the_immediate_source_at_each_hop() {
    replay_weighted_upper(
        &gpm::shared_tmvp_chain(),
        gpm::SHARED_TMVP_HASHES[1],
        |i, [base, _], previous, units| {
            if i == 8 {
                let source = previous.unwrap();
                assert_eq!(
                    units.subblock_at(32, 32).unwrap().vectors,
                    [
                        spatial_vector(source, 1, 0, 24, -28),
                        spatial_vector(source, 1, 0, -24, 28)
                    ]
                );
            } else if i == 11 {
                let source = previous.unwrap();
                assert_eq!(
                    units.subblock_at(28, 28).unwrap().vectors,
                    [spatial_vector(source, 2, 0, 21, -25), None]
                );
                assert_eq!(
                    units.at(32, 32).unwrap().motion,
                    SpatialMotion::Translational([
                        spatial_vector(source, 2, 0, 20, -24),
                        spatial_vector(base, 3, 0, 0, 0)
                    ])
                );
            }
        },
    );
}

#[test]
fn native_sbcol_replay_retains_both_producing_frames_across_rewinds() {
    for (from_l0, hash) in gpm::DISTINCT_TMVP_VTM {
        let mut first = None;
        replay_weighted_upper(
            &gpm::distinct_tmvp_chain(from_l0),
            hash,
            |i, _, previous, units| {
                if i == 5 {
                    first = previous;
                } else if i == 8 {
                    let earlier = first.unwrap();
                    let recent = previous.unwrap();
                    let pair = if from_l0 {
                        [
                            spatial_vector(recent, 1, 0, 24, -28),
                            spatial_vector(earlier, 0, 0, -48, 56),
                        ]
                    } else {
                        [
                            spatial_vector(earlier, 0, 0, 48, -56),
                            spatial_vector(recent, 1, 0, -24, 28),
                        ]
                    };
                    assert_eq!(units.subblock_at(32, 32).unwrap().vectors, pair);
                } else if i == 11 {
                    assert_eq!(
                        units.subblock_at(28, 28).unwrap().vectors,
                        [spatial_vector(previous.unwrap(), 2, 0, 21, -25), None]
                    );
                }
            },
        );
    }
}

#[test]
fn native_temporal_replay_resolves_each_lists_second_slot_after_reordering() {
    for (from_l0, hash, [dx, dy]) in gpm::MULTI_TMVP_VTM {
        let mut first = None;
        replay_weighted_upper(
            &gpm::multi_tmvp_chain(from_l0),
            hash,
            |i, _, previous, units| {
                if i == 5 {
                    first = previous;
                } else if i == 8 {
                    let earlier = first.unwrap();
                    let recent = previous.unwrap();
                    let pair = if from_l0 {
                        [
                            spatial_vector(recent, 1, 1, -24, 28),
                            spatial_vector(earlier, 0, 1, 72, -84),
                        ]
                    } else {
                        [
                            spatial_vector(earlier, 0, 1, -24, 28),
                            spatial_vector(recent, 1, 1, 48, -56),
                        ]
                    };
                    assert_eq!(
                        units.at(32, 32).unwrap().motion,
                        SpatialMotion::Translational(pair)
                    );
                } else if i == 11 {
                    assert_eq!(
                        units.subblock_at(20, 24).unwrap().vectors,
                        [spatial_vector(previous.unwrap(), 2, 0, dx, dy), None]
                    );
                }
            },
        );
    }
}

#[test]
fn native_temporal_replay_keeps_the_last_active_slot_when_colpic_changes() {
    for (last_col, hash, [x, y, dx, dy]) in gpm::FULL_TMVP_VTM {
        let mut first = None;
        replay_weighted_upper(
            &gpm::full_tmvp_chain(last_col),
            hash,
            |i, _, previous, units| {
                if i == 5 {
                    first = previous;
                } else if i == 8 {
                    assert_eq!(
                        units.at(32, 32).unwrap().motion,
                        SpatialMotion::Translational([
                            spatial_vector(previous.unwrap(), 1, 14, -24, 28),
                            spatial_vector(first.unwrap(), 0, 14, x, y),
                        ])
                    );
                } else if i == 11 {
                    assert_eq!(
                        units.subblock_at(20, 24).unwrap().vectors,
                        [spatial_vector(previous.unwrap(), 2, 0, dx, dy), None]
                    );
                }
            },
        );
    }
}

#[test]
fn a_p_colpic_replays_only_l0_before_the_b_slice_chooses_its_list() {
    for (second, hash, [dx, dy]) in gpm::P_COLPIC_VTM {
        replay_weighted_upper(
            &gpm::p_colpic_chain(second),
            hash,
            |i, _, previous, units| {
                if i == 8 {
                    let pair = [
                        spatial_vector(previous.unwrap(), 1, u8::from(second), 24, -28),
                        None,
                    ];
                    if second {
                        assert_eq!(
                            units.at(32, 32).unwrap().motion,
                            SpatialMotion::Translational(pair)
                        );
                    } else {
                        assert_eq!(units.subblock_at(32, 32).unwrap().vectors, pair);
                    }
                } else if i == 11 {
                    let mut expected = [None; 2];
                    expected[usize::from(second)] = spatial_vector(previous.unwrap(), 2, 0, dx, dy);
                    assert_eq!(units.subblock_at(20, 24).unwrap().vectors, expected);
                }
            },
        );
    }
}

#[test]
fn a_retained_strp_replays_from_its_original_frame_after_changing_lists() {
    let mut first = None;
    replay_weighted_upper(
        &gpm::inactive_tmvp_chain(true),
        gpm::RETAINED_TMVP_HASHES[1],
        |i, [base, _], previous, units| {
            if i == 8 {
                first = previous;
            } else if i == 11 {
                assert_eq!(
                    units.at(32, 32).unwrap().motion,
                    SpatialMotion::Translational([
                        spatial_vector(previous.unwrap(), 2, 0, 20, -24),
                        spatial_vector(base, 3, 0, 0, 0)
                    ])
                );
            } else if i == 14 {
                assert_eq!(
                    units.subblock_at(20, 24).unwrap().vectors,
                    [spatial_vector(first.unwrap(), 1, 0, 40, -52), None]
                );
            }
        },
    );
}

#[test]
fn mixed_temporal_replay_resolves_each_active_slot_before_the_next_colpic() {
    for (full, hash) in gpm::MIXED_SLOT_VTM {
        let mut first = None;
        replay_weighted_upper(
            &gpm::mixed_slot_chain(full),
            hash,
            |i, [base, _], previous, units| {
                let expected = match (i, full) {
                    (8, _) => {
                        first = previous;
                        return;
                    }
                    (11, false) => [
                        spatial_vector(previous.unwrap(), 2, 0, 20, -24),
                        spatial_vector(first.unwrap(), 1, 1, -48, 56),
                    ],
                    (11, true) => [
                        spatial_vector(first.unwrap(), 1, 14, 48, -56),
                        spatial_vector(first.unwrap(), 1, 14, -48, 56),
                    ],
                    (14, false) => [
                        spatial_vector(previous.unwrap(), 3, 0, 16, -20),
                        spatial_vector(base, 4, 0, 0, 0),
                    ],
                    (14, true) => [
                        spatial_vector(base, 4, 0, 0, 0),
                        spatial_vector(previous.unwrap(), 3, 0, -16, 20),
                    ],
                    _ => return,
                };
                assert_eq!(
                    units.at(32, 32).unwrap().motion,
                    SpatialMotion::Translational(expected)
                );
            },
        );
    }
}

#[test]
fn native_mixed_motion_replays_both_sources_after_a_picture_without_tmvp() {
    for mmvd in [false, true] {
        replay_weighted_upper(
            &gpm::mixed_export_chain(mmvd),
            gpm::MIXED_EXPORT_VTM[1],
            |i, [base, _], previous, units| {
                if i == 11 {
                    assert_eq!(
                        units.at(0, 0).unwrap().motion,
                        SpatialMotion::Translational([
                            spatial_vector(previous.unwrap(), 2, 0, 4, 0),
                            spatial_vector(base, 3, 0, 0, -4),
                        ])
                    );
                } else if i == 14 {
                    for (p, d) in [(16, 7), (28, 1)] {
                        assert_eq!(
                            units.subblock_at(p, p).unwrap().vectors,
                            [
                                spatial_vector(previous.unwrap(), 3, 0, d, 0),
                                spatial_vector(base, 4, 0, 0, -d),
                            ]
                        );
                    }
                }
            },
        );
    }
}

#[test]
fn inferred_zero_sym_mvd_preserves_both_same_poc_sources_at_display() {
    for enabled in [false, true] {
        let s = open("bi.vvc", ended(&without_hashes(&gpm::bi_colpic(enabled))));
        let frames = assemblies(&s).unwrap().frames();
        check_layered_displays(
            &s,
            gpm::BI_COLPIC_VTM[1],
            &[1, 2, 4, 5, 7, 8, 10, 11, 13, 14],
            |i, units| {
                if i == 11 {
                    let SpatialMotion::Translational(vectors) = units.at(16, 0).unwrap().motion
                    else {
                        panic!("expected weighted prediction")
                    };
                    assert_eq!(
                        vectors,
                        [
                            spatial_vector(frames[9].record, 3, 14, 0, 0),
                            spatial_vector(frames[10].record, 3, 14, 4, 4)
                        ]
                    );
                    assert_eq!(
                        units.subblock_at(16, 16).unwrap().vectors,
                        [spatial_vector(frames[10].record, 3, 0, 0, 0), None]
                    );
                } else if i == 14 {
                    assert_eq!(
                        units.subblock_at(16, 16).unwrap().vectors,
                        [None, spatial_vector(frames[13].record, 4, 0, 0, -3)]
                    );
                }
            },
        );
    }
}

#[test]
fn dependent_colpic_replay_attributes_const6_and_sbcol_to_their_actual_layers() {
    use gpm::SpatialProf;
    let original = SpatialProf::DEPENDENT_MERGE_VTM
        .into_iter()
        .map(|(case, scaled, [_, hash])| (case, case.dependent_merge_chain(scaled), hash, 12));
    let translated = SpatialProf::TRANSLATED_MERGE_VTM.into_iter().flat_map(
        |(case, offset, disabled, [_, hash])| {
            case.translated_merge_variants(offset, disabled)
                .map(move |data| (case, data, hash, 13))
        },
    );
    for (case, data, hash, direct) in original.chain(translated) {
        let s = open("merge.vvc", ended(&without_hashes(&data)));
        let frames = assemblies(&s).unwrap().frames();
        check_layered_displays(&s, hash, &[1, 2, 4, 5, 7, 8, 10, 11, 13, 14], |i, units| {
            let mv = |j: usize, poc, x, y| spatial_vector(frames[j].record, poc, 0, x, y);
            for (p, k) in [(16, 0), (28, 3)] {
                let vectors = match (i, case) {
                    (11, SpatialProf::L0) => {
                        [mv(10, 3, 20, 0), mv(8, 2, -32 - 64 * k, -36 - 64 * k)]
                    }
                    (11, SpatialProf::L1) => [None, mv(10, 3, 16, 0)],
                    (14, SpatialProf::L0) => [mv(11, 3, 0, 0), mv(direct, 4, 0, 0)],
                    (14, SpatialProf::L1) => [None, mv(direct, 4, 16, 2 * k - 3)],
                    _ => return,
                };
                assert_eq!(units.subblock_at(p, p).unwrap().vectors, vectors);
            }
        });
    }
}

#[test]
fn mixed_translation_keeps_the_base_and_colpic_distinct_at_the_same_poc() {
    use gpm::SpatialProf;
    for (case, left, slot, [_, hash]) in SpatialProf::SHARED_BASE_VTM {
        let data = case.shared_translated_base(left, slot);
        let s = open("shared.vvc", ended(&without_hashes(&data)));
        let frames = assemblies(&s).unwrap().frames();
        check_layered_displays(&s, hash, &[1, 2, 4, 5, 7, 8, 10, 11, 13, 14], |i, units| {
            if i != 11 {
                return;
            }
            let [direct, other] = case.pair(0, 1);
            let mv = |id: usize, j, x, y| spatial_vector(frames[id].record, 3, j, x, y);
            let source = |index| if slot == index { 9 } else { 10 };
            let SpatialMotion::Translational(vectors) = units.at(16, 0).unwrap().motion else {
                panic!("expected weighted prediction")
            };
            assert_eq!(vectors[direct], mv(source(14), 14, 16, 0));
            let [x, y] = case.pair([20, 4], [12, -4])[0];
            assert_eq!(vectors[other], mv(10, 14, x, y));
            let dx = case.pair(20, 16)[0];
            assert_eq!(
                units.subblock_at(16, 16).unwrap().vectors[direct],
                mv(source(0), 0, dx, 0)
            );
        });
    }
}

#[test]
fn mixed_translation_replays_the_actual_slots_with_local_or_disabled_tmvp() {
    use gpm::SpatialProf;
    for (case, slot, col, smvd, [_, hash]) in SpatialProf::LOCAL_TRANSLATION_VTM {
        let data = case.local_translation(slot, col, smvd);
        let s = open("translated.vvc", ended(&without_hashes(&data)));
        let frames = assemblies(&s).unwrap().frames();
        check_layered_displays(&s, hash, &[1, 2, 4, 5, 7, 8, 10, 11, 13, 14], |i, units| {
            if i != 11 {
                return;
            }
            let [direct, local] = case.pair(0, 1);
            let source = |j| frames[if j == slot { 9 } else { 10 }].record;
            let SpatialMotion::Translational(mv) = units.at(16, 0).unwrap().motion else {
                panic!("expected weighted prediction")
            };
            assert_eq!(mv[direct], spatial_vector(source(14), 3, 14, 0, 0));
            let d = case.pair(4, -4)[0];
            assert_eq!(mv[local], spatial_vector(frames[10].record, 3, 14, d, d));
            let vectors = units.subblock_at(16, 16).unwrap().vectors;
            if col.is_some() {
                let [x, y] = case.pair([2, 18], [14, -18])[0];
                assert_eq!(vectors[local], spatial_vector(frames[8].record, 2, 0, x, y));
                assert!(vectors[direct].is_none());
            } else {
                let [x, y] = case.pair([4, 0], [-31, -35])[0];
                assert_eq!(vectors[direct], spatial_vector(source(0), 3, 0, x, y));
            }
        });
    }
}

#[test]
fn dependent_colpic_zero_padding_keeps_the_upper_and_middle_reference_identities() {
    for (case, hash) in gpm::SpatialProf::DEPENDENT_ZERO_VTM {
        let s = open(
            "zero.vvc",
            ended(&without_hashes(&case.dependent_zero_chain())),
        );
        let frames = assemblies(&s).unwrap().frames();
        check_layered_displays(&s, hash, &[1, 2, 4, 5, 7, 8, 10, 11], |i, units| {
            if i == 11 {
                // Both MVs are zero. The second reference at POC 3 is
                // the middle PU, not the base PU with the same POC.
                let vectors = case.pair(
                    spatial_vector(frames[8].record, 2, 0, 0, 0),
                    spatial_vector(frames[10].record, 3, 0, 0, 0),
                );
                assert_eq!(units.subblock_at(16, 16).unwrap().vectors, vectors);
                assert_eq!(units.subblock_at(28, 28).unwrap().vectors, vectors);
            }
        });
    }
}

#[test]
fn dependent_colpic_replay_keeps_the_middle_source_distinct_from_the_base() {
    for (case, [_, hash]) in gpm::SpatialProf::DEPENDENT_EXPORT_VTM {
        let s = open(
            "dependent.vvc",
            ended(&without_hashes(&case.dependent_export_chain())),
        );
        let frames = assemblies(&s).unwrap().frames();
        check_layered_displays(&s, hash, &[1, 2, 4, 5, 7, 8, 10, 11, 13, 14], |i, units| {
            let mv = |j: usize, poc, x, y| spatial_vector(frames[j].record, poc, 0, x, y);
            if i == 11 {
                let [(a, pa), (b, pb)] = case.pair((8, 2), (10, 3));
                assert_eq!(
                    units.at(0, 0).unwrap().motion,
                    SpatialMotion::Translational([mv(a, pa, 4, 0), mv(b, pb, 0, -4)])
                );
            } else if i == 14 {
                let [(a, pa), (b, pb)] = case.pair((11, 3), (12, 4));
                for (p, d) in [(16, 7), (28, 1)] {
                    assert_eq!(
                        units.subblock_at(p, p).unwrap().vectors,
                        [mv(a, pa, d, 0), mv(b, pb, 0, -d)]
                    );
                }
            }
        });
    }
}

#[test]
fn repeated_ilrp_slots_replay_the_selected_layers_at_delayed_display() {
    for (case, hash) in gpm::RepeatedIlrp::VTM {
        let s = open("slots.vvc", ended(&without_hashes(&case.chain())));
        let frames = assemblies(&s).unwrap().frames();
        let second = if matches!(case, gpm::RepeatedIlrp::OtherLayer) {
            10
        } else {
            9
        };
        let graph = s.presentation();
        // The next upper picture triggers display of POC 3.
        assert_eq!(
            graph.action(graph.displays()[7].trigger).unwrap().record,
            frames[14].record
        );
        check_layered_displays(&s, hash, &[1, 2, 4, 5, 7, 8, 10, 11, 13, 14], |i, units| {
            let expected = match i {
                11 => {
                    let first = if matches!(case, gpm::RepeatedIlrp::NativeFirst) {
                        10
                    } else {
                        9
                    };
                    assert_eq!(
                        units.at(0, 0).unwrap().motion,
                        SpatialMotion::Translational([
                            spatial_vector(frames[8].record, 2, 0, 16, -16),
                            spatial_vector(frames[first].record, 3, 0, 0, -4),
                        ])
                    );
                    [
                        spatial_vector(frames[9].record, 3, 14, -4, 0),
                        spatial_vector(frames[second].record, 3, 14, 0, 4),
                    ]
                }
                14 => [
                    spatial_vector(frames[11].record, 3, 0, 0, 0),
                    spatial_vector(frames[12].record, 4, 0, 0, 4),
                ],
                _ => return,
            };
            assert_eq!(
                units.at(32, 32).unwrap().motion,
                SpatialMotion::Translational(expected)
            );
        });
    }
}

#[test]
fn mixed_history_replays_the_two_layers_and_the_following_colpic() {
    for (second, hash) in gpm::MIXED_HISTORY_VTM {
        let s = open(
            "history.vvc",
            ended(&without_hashes(&gpm::mixed_history_chain(second))),
        );
        let frames = assemblies(&s).unwrap().frames();
        let mv = |id: usize, poc, slot, x, y| spatial_vector(frames[id].record, poc, slot, x, y);
        check_layered_displays(&s, hash, &[1, 2, 4, 5, 7, 8, 10, 11, 13, 14], |i, units| {
            let expected = match (i, second) {
                (11, false) => [mv(8, 2, 0, 20, -24), mv(10, 3, 14, 0, 0)],
                (11, true) => [mv(5, 1, 14, 44, -56), mv(10, 3, 14, 0, 12)],
                (14, _) => [
                    mv(11, 3, 0, 16, -20),
                    mv(12, 4, 0, 0, if second { 8 } else { 0 }),
                ],
                _ => return,
            };
            assert_eq!(
                units.at(32, 32).unwrap().motion,
                SpatialMotion::Translational(expected)
            );
        });
    }
}

#[test]
fn mixed_replay_resolves_the_direct_colpic_and_both_same_poc_references() {
    for (case, [_, hash]) in gpm::RepeatedIlrp::DIRECT_COLPIC_VTM {
        let shifted = !matches!(case, gpm::RepeatedIlrp::DirectColPic);
        let s = open("direct-col.vvc", ended(&without_hashes(&case.chain())));
        let frames = assemblies(&s).unwrap().frames();
        let mv = |id: usize, poc, slot, x, y| spatial_vector(frames[id].record, poc, slot, x, y);
        check_layered_displays(&s, hash, &[1, 2, 4, 5, 7, 8, 10, 11, 13, 14], |i, units| {
            let expected = match i {
                11 => {
                    let sb = if shifted {
                        [None, mv(9, 3, 0, 16, 0)]
                    } else {
                        [mv(8, 2, 0, 0, 0), mv(9, 3, 0, 0, 0)]
                    };
                    for (x, y) in [(16, 16), (28, 28)] {
                        assert_eq!(units.subblock_at(x, y).unwrap().vectors, sb);
                    }
                    let dx = if shifted { 16 } else { 0 };
                    [mv(9, 3, 14, dx - 4, 0), mv(10, 3, 14, dx, 4)]
                }
                14 => {
                    let (dx0, dx1) = if shifted { (4, 16) } else { (0, 0) };
                    [mv(11, 3, 0, dx0, 0), mv(12, 4, 0, dx1, 4)]
                }
                _ => return,
            };
            assert_eq!(
                units.at(32, 32).unwrap().motion,
                SpatialMotion::Translational(expected)
            );
        });
    }
}

#[test]
fn mixed_gpm_replay_keeps_both_slot_14_sources_and_the_following_field() {
    for (case, [_, hash]) in gpm::MixedGpm::VTM {
        let (short_mvp, long_mvp) = if matches!(
            case,
            gpm::MixedGpm::UnscaledBaseColPic | gpm::MixedGpm::UnscaledLateBase
        ) {
            (-48, 0)
        } else {
            (0, 16)
        };
        let (dx, dy, x, y) = match case {
            gpm::MixedGpm::Native => (16, 0, 16, -10),
            gpm::MixedGpm::UnscaledDirectColPic
            | gpm::MixedGpm::UnscaledMiddleFirst
            | gpm::MixedGpm::ScaledMiddleFirst => (16, -4, 9, -7),
            gpm::MixedGpm::UnscaledBaseColPic | gpm::MixedGpm::UnscaledLateBase => (0, 0, -7, -10),
            _ => (12, -4, 19, -7),
        };
        // With layer 2 first, both slot 14 references name
        // layer 0. L1[0] names layer 2 at the same POC.
        let (first, last) = if matches!(
            case,
            gpm::MixedGpm::UnscaledLateBase
                | gpm::MixedGpm::UnscaledMiddleFirst
                | gpm::MixedGpm::ScaledMiddleFirst
        ) {
            (10, 9)
        } else {
            (9, 10)
        };
        let s = open("mixed-gpm.vvc", ended(&without_hashes(&case.chain())));
        let frames = assemblies(&s).unwrap().frames();
        let mv = |id: usize, poc, slot, x, y| spatial_vector(frames[id].record, poc, slot, x, y);
        check_layered_displays(&s, hash, &[1, 2, 4, 5, 7, 8, 10, 11, 13, 14], |i, units| {
            let expected = match i {
                11 => {
                    assert_eq!(units.at(16, 16).unwrap().motion, SpatialMotion::Geometric);
                    assert_eq!(
                        units.at(0, 0).unwrap().motion,
                        SpatialMotion::Translational([
                            mv(8, 2, 0, short_mvp + 4, 0),
                            mv(first, 3, 0, long_mvp, -4)
                        ])
                    );
                    assert_eq!(
                        units.at(16, 0).unwrap().motion,
                        SpatialMotion::Translational([
                            mv(9, 3, 14, long_mvp - 4, -4),
                            mv(last, 3, 14, long_mvp, 0)
                        ])
                    );
                    assert_eq!(
                        units.at(0, 16).unwrap().motion,
                        SpatialMotion::Translational([
                            mv(8, 2, 0, short_mvp + 8, 0),
                            mv(last, 3, 14, long_mvp, -4)
                        ])
                    );
                    [mv(9, 3, 14, dx - 4, dy), mv(last, 3, 14, dx, dy + 4)]
                }
                14 => {
                    assert_eq!(
                        units.subblock_at(16, 16).unwrap().vectors,
                        [None, mv(12, 4, 0, x, y)]
                    );
                    [mv(11, 3, 0, short_mvp + 4, 0), mv(12, 4, 0, dx, 0)]
                }
                _ => return,
            };
            assert_eq!(
                units.at(32, 32).unwrap().motion,
                SpatialMotion::Translational(expected)
            );
        });
    }
}

#[test]
fn mixed_gpm_replay_reads_the_middle_layers_temporal_partition_on_the_next_picture() {
    let data = gpm::MixedGpm::temporal_middle_chain();
    let s = open("middle-gpm.vvc", ended(&without_hashes(&data)));
    let frames = assemblies(&s).unwrap().frames();
    let mv = |id: usize, poc, x, y| spatial_vector(frames[id].record, poc, 0, x, y);
    let hash = gpm::MixedGpm::TEMPORAL_MIDDLE_VTM[1];
    check_layered_displays(&s, hash, &[1, 2, 4, 5, 7, 8, 10, 11, 13, 14], |i, units| {
        if i == 11 {
            assert_eq!(units.at(32, 32).unwrap().motion, SpatialMotion::Geometric);
            assert_eq!(
                units.at(0, 0).unwrap().motion,
                SpatialMotion::Translational([mv(8, 2, 4, 0), mv(10, 3, 16, -4)])
            );
        } else if i == 14 {
            assert_eq!(
                units.subblock_at(16, 16).unwrap().vectors,
                [None, mv(12, 4, -12, 0)]
            );
            assert_eq!(
                units.at(32, 32).unwrap().motion,
                SpatialMotion::Translational([mv(11, 3, 0, 0), mv(12, 4, 12, 0)])
            );
        }
    });
}

#[test]
fn mixed_gpm_replay_keeps_the_local_colpic_and_both_slot_14_bindings() {
    for (case, [_, hash]) in gpm::MixedGpm::LOCAL_COLPIC_VTM {
        let temporal = !matches!(case, gpm::MixedGpm::LocalColPic);
        let single = matches!(case, gpm::MixedGpm::UnscaledTemporal);
        let other = if single { 9 } else { 10 };
        let s = open("local-col-gpm.vvc", ended(&without_hashes(&case.chain())));
        let frames = assemblies(&s).unwrap().frames();
        let mv = |id: usize, poc, slot, x, y| spatial_vector(frames[id].record, poc, slot, x, y);
        check_layered_displays(&s, hash, &[1, 2, 4, 5, 7, 8, 10, 11, 13, 14], |i, units| {
            let dx = if temporal { 0 } else { -4 };
            let dy = if single { -4 } else { dx };
            let expected = match i {
                8 => {
                    assert_eq!(
                        units.subblock_at(32, 32).unwrap().vectors,
                        [mv(5, 1, 0, 24, -28), mv(5, 1, 0, -24, 28)]
                    );
                    return;
                }
                11 => {
                    assert_eq!(units.at(16, 16).unwrap().motion, SpatialMotion::Geometric);
                    assert_eq!(
                        units.at(0, 16).unwrap().motion,
                        SpatialMotion::Translational([
                            mv(8, 2, 0, 20, -16),
                            mv(other, 3, 14, 0, -4)
                        ])
                    );
                    [mv(9, 3, 14, dx - 4, dy), mv(other, 3, 14, dx, dy + 4)]
                }
                14 => {
                    let (x, y) = if single {
                        (-7, -7)
                    } else if temporal {
                        (-7, -10)
                    } else {
                        (3, -7)
                    };
                    assert_eq!(
                        units.subblock_at(16, 16).unwrap().vectors,
                        [None, mv(12, 4, 0, x, y)]
                    );
                    [mv(11, 3, 0, 16, -16), mv(12, 4, 0, dx, 0)]
                }
                _ => return,
            };
            assert_eq!(
                units.at(32, 32).unwrap().motion,
                SpatialMotion::Translational(expected)
            );
        });
    }
}

#[test]
fn a_nonleading_scaled_base_replays_without_a_colpic_at_delayed_display() {
    for (data, geometric, hash) in gpm::MixedGpm::nonleading_base_without_tmvp() {
        let s = open("spatial.vvc", ended(&without_hashes(&data)));
        let frames = assemblies(&s).unwrap().frames();
        check_layered_displays(&s, hash, &[1, 2, 4, 5, 7, 8, 10, 11, 13, 14], |i, units| {
            if i == 11 {
                assert_eq!(
                    units.at(16, 16).unwrap().motion,
                    if geometric {
                        SpatialMotion::Geometric
                    } else {
                        SpatialMotion::Subblock
                    }
                );
                assert_eq!(
                    units.at(0, 0).unwrap().motion,
                    SpatialMotion::Translational([
                        spatial_vector(frames[8].record, 2, 0, 4, 0),
                        spatial_vector(frames[10].record, 3, 0, 0, -4),
                    ])
                );
                assert_eq!(
                    units.at(16, 0).unwrap().motion,
                    SpatialMotion::Translational([
                        spatial_vector(frames[9].record, 3, 14, -4, -4),
                        spatial_vector(frames[9].record, 3, 14, 0, 0),
                    ])
                );
            }
        });
    }
}

#[test]
fn inactive_strps_do_not_create_symmetric_pairs_during_replay() {
    for (future, _, digest) in gpm::SAME_SIDE_SMVD_VTM {
        let good = without_hashes(&gpm::same_side_smvd(future));
        let control = open("same-side.vvc", ended(&good));
        let frames = assemblies(&control).unwrap().frames();
        check_layered_displays(&control, digest, &REORDERED_DISPLAYS, |i, units| {
            if i == 8 {
                let (id, poc, x, y) = if future {
                    (5, 2, -12, 12)
                } else {
                    (2, 0, 0, 0)
                };
                let mv = |slot| spatial_vector(frames[id].record, poc, slot, x, y);
                assert_eq!(
                    units.at(32, 32).unwrap().motion,
                    SpatialMotion::Translational([mv(1), mv(0)])
                );
            }
        });
    }
}

#[test]
fn replay_keeps_the_native_smvd_slot_and_the_reordered_affine_source() {
    for (future_l0, symmetric, _, digest) in gpm::SYMMETRIC_COLPIC_VTM {
        let data = without_hashes(&gpm::symmetric_colpic(future_l0, symmetric));
        let s = open("symmetric.vvc", ended(&data));
        let frames = assemblies(&s).unwrap().frames();
        check_layered_displays(&s, digest, &REORDERED_DISPLAYS, |i, units| {
            if i == 8 {
                let (a, b, p, q, d) = if future_l0 {
                    (5, 2, 2, 0, 0)
                } else {
                    (2, 5, 0, 2, 12)
                };
                assert_eq!(
                    units.at(32, 32).unwrap().motion,
                    SpatialMotion::Translational([
                        spatial_vector(frames[a].record, p, u8::from(!symmetric), d, -d),
                        spatial_vector(frames[b].record, q, 0, -d, d),
                    ])
                );
            } else if i == 11 {
                for (xy, dx, dy) in [(16, -4, 11), (28, 20, -19)] {
                    let (x, y) = if future_l0 { (0, 0) } else { (dx, dy) };
                    assert_eq!(
                        units.subblock_at(xy, xy).unwrap().vectors,
                        [None, spatial_vector(frames[8].record, 1, 0, x, y)]
                    );
                }
            }
        });
    }
}

#[test]
fn mixed_smvd_replay_keeps_original_slots_and_collocated_frame_ids() {
    for (case, [_, digest]) in gpm::MixedSmvd::VTM {
        let data = without_hashes(&case.chain());
        let s = open("mixed-smvd.vvc", ended(&data));
        let frames = assemblies(&s).unwrap().frames();
        check_layered_displays(&s, digest, &REORDERED_DISPLAYS, |i, units| {
            if i == 8 {
                let ([l0, l1], d) = case.corner();
                let (a, b, p, q) = if matches!(case, gpm::MixedSmvd::Reverse) {
                    (5, 2, 2, 0)
                } else {
                    (2, 5, 0, 2)
                };
                assert_eq!(
                    units.at(32, 32).unwrap().motion,
                    SpatialMotion::Translational([
                        spatial_vector(frames[a].record, p, l0, d, -d),
                        spatial_vector(frames[b].record, q, l1, -d, d),
                    ])
                );
            } else if i == 11 {
                for (xy, dx, dy) in case.const4() {
                    assert_eq!(
                        units.subblock_at(xy, xy).unwrap().vectors,
                        [None, spatial_vector(frames[8].record, 1, 0, dx, dy)]
                    );
                }
            }
        });
    }
}

#[test]
fn mixed_ilrp_replay_recovers_with_the_independent_colpic() {
    use codec_vvc::decode::DecodeError;
    let recover = |good: Vec<u8>| {
        let bad = without_hashes(&gpm::shifted_smvd());
        let good = without_hashes(&good);
        let control = open("clean.vvc", ended(&good));
        let s = open("mixed.vvc", ended(&[bad, good].concat()));
        let frames = assemblies(&s).unwrap().frames();
        assert_eq!(frames.len(), 24);
        let mut cursor = playback().video();
        let _ = ready(&mut cursor, &s, 5);
        for i in [8, 7, 11, 10] {
            let DecodeState::Undecodable { missing_prereq, .. } = select(&mut cursor, &s, i) else {
                panic!("published a partial AU at PU {i}")
            };
            assert_eq!(missing_prereq.frame_id(), frames[8].record);
            assert_eq!(missing_prereq.stage(), "picture.preflight");
            assert!(matches!(
                yams_diagnostics::find_source::<DecodeError>(&missing_prereq),
                Some(DecodeError::Unsupported("mixed or subpicture RPR"))
            ));
        }
        for i in [11, 5] {
            assert_eq!(
                ready(&mut cursor, &s, 12 + i),
                ready(&mut playback().video(), &control, i)
            );
        }
        control
    };
    for (case, plain, temporal) in gpm::SpatialProf::NATIVE_MIXED_VTM {
        let control = recover(case.native_mixed_chain(true));
        let off = open(
            "plain.vvc",
            ended(&without_hashes(&case.native_mixed_chain(false))),
        );
        check_mixed_amvp_replay(&off, case, plain, 3, [0, 0]);
        check_mixed_amvp_replay(&control, case, temporal, 3, case.pair(48, 0));
        let (bi, digest) = case.independent_smvd();
        let restored = recover(bi);
        check_mixed_amvp_replay(&restored, case, digest, 3, case.pair(48, 0));

        for (data, digest, dx) in case.split_independent_strps() {
            let s = open("split.vvc", ended(&without_hashes(&data)));
            let id = assemblies(&s).unwrap().frames()[5].record;
            check_layered_displays(&s, digest, &[1, 2, 4, 5, 7, 8, 10, 11], |i, units| {
                if i == 8 {
                    assert_eq!(
                        units.subblock_at(0, 0).unwrap().vectors,
                        case.pair(spatial_vector(id, 1, 0, dx, -16), None)
                    );
                }
            });
        }
        let (good, digest) = case.independent_tmvp();
        for session in [
            recover(good),
            open(
                "last.vvc",
                ended(&without_hashes(&case.last_independent_colpic(false))),
            ),
        ] {
            let frames = assemblies(&session).unwrap().frames();
            check_layered_displays(&session, digest, &[1, 2, 4, 5, 7, 8, 10, 11], |i, units| {
                let mv = |j: usize, poc, x, y| spatial_vector(frames[j].record, poc, 0, x, y);
                if i == 8 {
                    // SbCol reads hidden PU 6. Its short-term candidate
                    // refers to the previous upper picture at PU 5.
                    assert_eq!(
                        units.subblock_at(0, 0).unwrap().vectors,
                        case.pair(mv(5, 1, 0, -16), None)
                    );
                } else if i == 11 {
                    assert_eq!(
                        units.at(0, 0).unwrap().motion,
                        SpatialMotion::Translational(case.pair(mv(8, 2, -48, -16), mv(9, 3, 0, 0)))
                    );
                }
            });
        }
    }
}

#[test]
fn bidirectional_colpic_replays_both_lists_and_the_reordered_successor() {
    let cases = gpm::BIDIRECTIONAL_STRPS
        .into_iter()
        .enumerate()
        .chain(gpm::RESAMPLED_STRPS.into_iter().enumerate());
    for (n, (data, [dx, dy], digest)) in cases {
        let clean = open("original.vvc", ended(data));
        let s = open("reordered.vvc", ended(&without_hashes(data)));
        let frames = assemblies(&s).unwrap().frames();
        check_upper_displays(&s, &clean, 2, digest, &[1, 5, 3, 7], |i, units| {
            if i == 5 {
                assert_eq!(
                    units.at(0, 0).unwrap().motion,
                    SpatialMotion::Translational([
                        spatial_vector(frames[1].record, 0, n as u8, dx, dy),
                        spatial_vector(frames[3].record, 2, (1 - n) as u8, -dx, -dy),
                    ])
                );
            } else if i == 7 {
                assert_eq!(
                    units.at(0, 0).unwrap().motion,
                    SpatialMotion::Translational([
                        spatial_vector(frames[5].record, 1, 0, 2 * dx, 2 * dy),
                        None,
                    ])
                );
            }
        });
    }
}

fn replay_after_scaled_colpic(layers: usize, bad: &[u8], original: &[u8]) -> AnalysisSession {
    use codec_vvc::VvcCodecError;
    let session = open(
        "restart.vvc",
        ended(&[without_hashes(bad), without_hashes(original)].concat()),
    );
    let clean = open("original.vvc", ended(original));
    let frames = assemblies(&session).unwrap().frames();
    let mut cursor = playback().video();
    let upper = |au: usize| (au + 1) * layers - 1;
    let _ = ready(&mut cursor, &session, upper(1));
    for i in [upper(2), upper(3)] {
        let DecodeState::Undecodable { missing_prereq, .. } = select(&mut cursor, &session, i)
        else {
            panic!("published PU {i}")
        };
        assert_eq!(missing_prereq.frame_id(), frames[2 * layers].record);
        assert_eq!(missing_prereq.stage(), "picture.decode");
        assert!(matches!(
            yams_diagnostics::find_source::<VvcCodecError>(&missing_prereq),
            Some(VvcCodecError::InvalidPicture {
                reason: "incompatible collocated reference geometry"
            })
        ));
    }
    for i in [3, 0, 2, 1, 3].map(upper) {
        assert_eq!(
            ready(&mut cursor, &session, i + 4 * layers),
            ready(&mut playback().video(), &clean, i)
        );
    }
    session
}

#[test]
fn a_resized_producer_colpic_fails_before_replaying_the_next_sequence() {
    replay_after_scaled_colpic(2, &gpm::wrong_producer_colpic(), gpm::RESAMPLED_STRPS[1].0);
}

#[test]
fn a_scaled_ilrp_cannot_replace_the_native_bidirectional_colpic_on_replay() {
    replay_after_scaled_colpic(
        3,
        &gpm::scaled_colpic_instead_of_native(),
        gpm::BIDIRECTIONAL_RPR[0].0,
    );
    for (n, col, _, (data, [dx, dy], digest)) in gpm::MULTI_LAYER_COLPICS {
        let control = open("original.vvc", ended(data));
        let s = open("reordered.vvc", ended(&without_hashes(data)));
        let frames = assemblies(&s).unwrap().frames();
        check_upper_displays(&s, &control, 3, digest, &[2, 8, 5, 11], |i, units| {
            let mv = |j: usize, poc, slot, x, y| spatial_vector(frames[j].record, poc, slot, x, y);
            let at = |x, y| units.at(x, y).unwrap().motion;
            if i == 8 {
                let mut slots = [0, 0];
                slots[1 - n] = col + 1;
                assert_eq!(
                    at(0, 0),
                    SpatialMotion::Translational([
                        mv(2, 0, slots[0], dx, dy),
                        mv(5, 2, slots[1], -dx, -dy)
                    ])
                );
                if n == 0 {
                    assert_eq!(
                        at(32, 0),
                        SpatialMotion::Translational([mv(2, 0, 0, 0, 0), mv(7, 1, 0, 0, 0)])
                    );
                    if col == 2 {
                        // Slot 1 on each list names a different lower PU.
                        assert_eq!(
                            at(32, 48),
                            SpatialMotion::Translational([mv(6, 1, 1, 0, 0), mv(7, 1, 1, 0, 0)])
                        );
                    }
                } else {
                    assert_eq!(
                        at(32, 0),
                        SpatialMotion::Translational([mv(6, 1, 0, 0, -12), None])
                    );
                }
            } else if i == 11 {
                assert_eq!(
                    at(0, 0),
                    SpatialMotion::Translational([mv(8, 1, 0, 2 * dx, 2 * dy), None])
                );
            }
        });
    }
}

#[test]
fn references_after_a_failed_colpic_stay_in_the_restarted_sequence() {
    let session = replay_after_scaled_colpic(
        3,
        &gpm::wrong_colpic_with_scaled_strps(),
        gpm::MULTI_LAYER_STRPS[1].0,
    );
    let frames = assemblies(&session).unwrap().frames();
    let mut cursor = playback().video();
    // The first twelve PUs precede the new CVS. Seek through its
    // successor first, then verify both reference records on replay.
    for i in [23, 20, 23] {
        let DecodeState::Ready(image) = select(&mut cursor, &session, i) else {
            panic!("missing restarted PU {i}")
        };
        let units = image.blocks.as_ref().unwrap().coding_units().unwrap();
        let (x, source, dx, dy) = if i == 20 {
            (32, 18, 0, -12) // Layer 0, not ColPic at the same POC.
        } else {
            (0, 20, 128, -64) // Upper POC 1.
        };
        assert_eq!(
            units.at(x, 0).unwrap().motion,
            SpatialMotion::Translational([
                spatial_vector(frames[source].record, 1, 0, dx, dy),
                None
            ])
        );
    }
}

#[test]
fn native_colpic_replay_recovers_after_an_unusable_future_strp() {
    use codec_vvc::VvcCodecError;
    let clean = open("native.vvc", ended(gpm::NATIVE_STRPS));
    let session = open(
        "restart.vvc",
        ended(
            &[
                without_hashes(&gpm::unavailable_future_strp()),
                without_hashes(gpm::NATIVE_STRPS),
            ]
            .concat(),
        ),
    );
    let frames = assemblies(&session).unwrap().frames();
    assert_eq!(frames.len(), 16);
    let mut cursor = playback().video();
    let _ = ready(&mut cursor, &session, 3);
    for i in [5, 7] {
        let DecodeState::Undecodable { missing_prereq, .. } = select(&mut cursor, &session, i)
        else {
            panic!("published PU {i}")
        };
        // Ordering rejects the complete POC 1 AU before preflight.
        assert_eq!(missing_prereq.frame_id(), frames[4].record);
        assert_eq!(missing_prereq.stage(), "picture.decode");
        assert!(matches!(
            yams_diagnostics::find_source::<VvcCodecError>(&missing_prereq),
            Some(VvcCodecError::InvalidPicture {
                reason: "invalid reference picture"
            })
        ));
    }
    for i in [15, 9, 11, 13, 15] {
        let DecodeState::Ready(image) = select(&mut cursor, &session, i) else {
            panic!("failed PU {i}")
        };
        assert_eq!(image.planes, ready(&mut playback().video(), &clean, i - 8));
        let units = image.blocks.as_ref().unwrap().coding_units().unwrap();
        let mv = |j: usize, poc, slot, x, y| spatial_vector(frames[j].record, poc, slot, x, y);
        if i == 13 {
            assert_eq!(
                units.at(12, 8).unwrap().motion,
                SpatialMotion::Translational([mv(9, 0, 2, -64, 96), None])
            );
        } else if i == 15 {
            // L1[3] still names the upper POC 0 PU, never the
            // independent layer's L1[2] at the same POC.
            assert_eq!(
                units.at(12, 8).unwrap().motion,
                SpatialMotion::Translational([None, mv(13, 2, 0, -32, 48)])
            );
            assert_eq!(
                units.at(16, 4).unwrap().motion,
                SpatialMotion::Translational([mv(14, 3, 0, 0, 0), mv(9, 0, 3, -96, 144)])
            );
        }
    }
}

#[test]
fn dependent_amvp_replays_the_native_middle_layer_and_its_upper_successor() {
    for (case, scaled, hashes, _) in gpm::SpatialProf::DEPENDENT_AMVP_VTM {
        for (disabled, hash) in [true, false].into_iter().zip(hashes) {
            let data = case.dependent_amvp_chain(scaled, disabled);
            let s = open("amvp.vvc", ended(&without_hashes(&data)));
            let dx = if case == gpm::SpatialProf::L1 { 16 } else { 0 };
            check_mixed_amvp_replay(&s, case, hash, 4, [dx, 0]);
        }
    }
}

fn check_mixed_amvp_replay(
    session: &AnalysisSession,
    case: gpm::SpatialProf,
    hash: &str,
    direct: usize,
    [dx0, dx1]: [i32; 2],
) {
    let frames = assemblies(session).unwrap().frames();
    check_layered_displays(session, hash, &[1, 2, 4, 5, 7, 8, 10, 11], |i, units| {
        let mv = |j: usize, poc, x, y| spatial_vector(frames[j].record, poc, 0, x, y);
        if i == 5 {
            let [(a, pa), (b, pb)] = case.pair((2, 0), (direct, 1));
            assert_eq!(
                units.subblock_at(0, 0).unwrap().vectors,
                [mv(a, pa, dx0 - 2, -2), mv(b, pb, dx1 + 2, 2)]
            );
        } else if i == 8 {
            let [first, _] = case.pair(mv(5, 1, dx0 - 2, -2), mv(5, 1, dx1 + 2, 2));
            assert_eq!(
                units.subblock_at(0, 0).unwrap().vectors,
                case.pair(first, None)
            );
        }
    });
}

const REORDERED_DISPLAYS: [usize; 8] = [1, 2, 7, 8, 4, 5, 10, 11];

fn check_layered_displays(
    s: &AnalysisSession,
    digest: &str,
    order: &[usize],
    check: impl Fn(usize, &dyn analyzer_playback::CodingUnits),
) {
    check_upper_displays(s, s, 3, digest, order, check)
}

// The last coded PU in each AU is the upper layer. Compare every
// display with a cold decode and the upper layer with VTM in output order.
fn check_upper_displays(
    s: &AnalysisSession,
    control: &AnalysisSession,
    layers: usize,
    digest: &str,
    order: &[usize],
    check: impl Fn(usize, &dyn analyzer_playback::CodingUnits),
) {
    let graph = s.presentation();
    let mut cursor = playback().video();
    let mut hash = Sha256::new();
    assert_eq!(graph.displays().len(), order.len());
    for (event, &i) in graph.displays().iter().zip(order) {
        assert_eq!(event.target, Ok(graph.pictures()[i].id));
        let record = graph.action(event.trigger).unwrap().record;
        let DecodeState::Ready(image) =
            cursor.decode_selection(s, record, VideoSelection::Display(event.id), || false)
        else {
            panic!("missing reordered PU {i}")
        };
        assert_eq!(image.planes, ready(&mut playback().video(), control, i));
        if !(i + 1).is_multiple_of(layers) {
            continue;
        }
        for plane in image.planes.as_u16().unwrap() {
            for sample in plane {
                hash.update(sample.to_le_bytes());
            }
        }
        let units = image.blocks.as_ref().unwrap().coding_units().unwrap();
        check(i, units);
    }
    assert_eq!(format!("{:x}", hash.finalize()), digest);
}

#[test]
fn reordered_temporal_prediction_keeps_the_original_source_at_display() {
    for (future_l1, [dx, dy], _, digest) in gpm::REORDERED_TMVP_VTM {
        let data = gpm::reordered_tmvp_chain(future_l1);
        let s = open("reordered.vvc", ended(&without_hashes(&data)));
        let frames = assemblies(&s).unwrap().frames();
        check_layered_displays(&s, digest, &REORDERED_DISPLAYS, |i, units| {
            if i == 8 {
                let [(a, p), (b, q)]: [(usize, i32); 2] = if future_l1 {
                    [(2, 0), (5, 2)]
                } else {
                    [(5, 2), (2, 0)]
                };
                assert_eq!(
                    units.at(32, 32).unwrap().motion,
                    SpatialMotion::Translational([
                        spatial_vector(frames[a].record, p, 0, 36, -40),
                        spatial_vector(frames[b].record, q, 0, -24, 28)
                    ])
                );
            } else if i == 11 {
                let mut pair = [None; 2];
                pair[usize::from(future_l1)] = spatial_vector(frames[8].record, 1, 0, dx, dy);
                assert_eq!(units.subblock_at(20, 24).unwrap().vectors, pair);
            }
        });
    }
}

#[test]
fn mixed_temporal_replay_uses_the_already_decoded_future_upper_frame() {
    for (temporal, _, digest) in gpm::MIXED_REORDERED_VTM {
        let data = gpm::mixed_reordered_chain(temporal);
        let s = open("mixed-reordered.vvc", ended(&without_hashes(&data)));
        let frames = assemblies(&s).unwrap().frames();
        check_layered_displays(&s, digest, &REORDERED_DISPLAYS, |i, units| {
            let vector =
                |frame: usize, poc, dx, dy| spatial_vector(frames[frame].record, poc, 0, dx, dy);
            let (x, y, expected) = match (i, temporal) {
                (8, true) => (20, 24, [None, vector(5, 2, -8, 8)]),
                (8, false) => (32, 0, [vector(5, 2, -2, -34), vector(6, 1, 2, 34)]),
                (11, true) => (20, 24, [vector(9, 3, 0, 0), vector(8, 1, 8, -4)]),
                (11, false) => (20, 24, [vector(8, 1, -28, 36), vector(9, 3, -12, 16)]),
                _ => return,
            };
            assert_eq!(units.subblock_at(x, y).unwrap().vectors, expected);
        });
    }
}

#[test]
fn weighted_direct_prediction_keeps_two_distinct_sources_at_the_same_poc() {
    for (data, gpm, hash) in [
        (
            gpm::native_dual_ciip_upper(),
            false,
            "6f71812a6520bf6d9d408ef2909a80afac6afd273398dc098410ff95819419c2",
        ),
        // The intra base at L0[0] supplies no temporal candidate.
        (
            gpm::temporal_dual_ciip_upper(false),
            false,
            "6f71812a6520bf6d9d408ef2909a80afac6afd273398dc098410ff95819419c2",
        ),
        (
            gpm::mixed_temporal_dual_ciip_upper(false),
            false,
            "7ebcd95c4dfc28bcb2aac1fedf96a610e49c05d6e478d0d637fa04dc60d8f732",
        ),
        (
            gpm::scaled_dual_ciip_upper(),
            false,
            "856166566908a4d6812a7efc4479591ca46ab47e2a550637abc69befd30dbb3e",
        ),
        (
            gpm::scaled_dual_gpm_upper(),
            true,
            "8f0182ce876689bb4ced52776d01a8cd96fea58cfb5d80937c5ae87570df2ea3",
        ),
        (
            gpm::mixed_dual_ciip_upper(true),
            false,
            "aac7001651dab195c0980ad46c8fcb416898d6e6862ded81ed805237425b29ca",
        ),
    ] {
        replay_weighted_upper(&data, hash, |i, [base, middle], _, units| {
            if i != 2 {
                return;
            }
            let pair = [(middle, 1, 16), (base, 0, 0)].map(|(record, slot, dx_16)| {
                Some(SpatialTranslation {
                    source: ReferenceSource::Coded(record),
                    poc: 0,
                    slot,
                    dx_16,
                    dy_16: 0,
                })
            });
            assert_ne!(base, middle);
            for x in [12, 20] {
                assert_eq!(
                    units.at(x, 0).unwrap().motion,
                    SpatialMotion::Translational(pair)
                );
            }
            assert_eq!(
                units.at(24, 0).unwrap().motion,
                if gpm {
                    SpatialMotion::Geometric
                } else {
                    SpatialMotion::Translational(pair)
                }
            );
            assert_eq!(units.subblock_at(32, 0).unwrap().vectors, pair);
        });
    }
}

#[test]
fn weighted_colpic_preserves_both_base_slots_for_sbcol_after_ciip_or_gpm() {
    for (data, gpm, hash) in [
        (
            gpm::temporal_dual_ciip_upper(true),
            false,
            "d4ff3a91d666e89f04265e2c5d89885231607dc061288799ad1f9a60ad04e35d",
        ),
        (
            gpm::mixed_temporal_dual_ciip_upper(true),
            false,
            "14cd4bcb3c102b86f5d0a0177d22a491f5644c42b13b861e332ff1fc2b23f2ec",
        ),
        (
            gpm::mixed_temporal_dual_gpm_upper(),
            true,
            "1e9c2ba304ac0b7f508aacdb4d979bbf79310a9a46206f5227f17b35f2cce825",
        ),
    ] {
        replay_weighted_upper(&data, hash, |i, [base, middle], _, units| {
            if i != 2 {
                return;
            }
            let vector = |record, slot, dx_16| {
                Some(SpatialTranslation {
                    source: ReferenceSource::Coded(record),
                    poc: 0,
                    slot,
                    dx_16,
                    dy_16: 0,
                })
            };
            let pair = [vector(middle, 1, -16), vector(base, 0, 16)];
            for (x, y) in [(12, 0), (0, 40)] {
                assert_eq!(
                    units.at(x, y).unwrap().motion,
                    SpatialMotion::Translational(pair)
                );
            }
            assert_eq!(
                units.at(24, 0).unwrap().motion,
                if gpm {
                    SpatialMotion::Geometric
                } else {
                    SpatialMotion::Translational(pair)
                }
            );
            assert_eq!(
                units.subblock_at(32, 0).unwrap().vectors,
                [vector(base, 0, 16); 2]
            );
        });
    }
}

#[test]
fn temporal_affine_candidates_keep_their_actual_reference_layers() {
    for (sbcol, hash) in [
        (
            true,
            "a4df873369d02f31ae7b88946b2bf1d5b127d1dbf45811287c53fe1ab4e0fb8e",
        ),
        (
            false,
            "81ac6e384f24e5bea58e6fff4a5618dd289a02e6604b3d85769d857f002c7064",
        ),
    ] {
        replay_weighted_upper(
            &gpm::temporal_affine_upper(sbcol),
            hash,
            |i, [base, middle], _, units| {
                if i != 2 {
                    return;
                }
                let slots = if sbcol {
                    [(middle, 1, -16, 0), (base, 0, 16, 0)]
                } else {
                    [(base, 0, 16, 128); 2]
                };
                let pair = slots.map(|(record, slot, dx_16, dy_16)| {
                    Some(SpatialTranslation {
                        source: ReferenceSource::Coded(record),
                        poc: 0,
                        slot,
                        dx_16,
                        dy_16,
                    })
                });
                assert_eq!(
                    units.at(24, 0).unwrap().motion,
                    SpatialMotion::Translational(pair)
                );
                assert_eq!(units.subblock_at(32, 0).unwrap().vectors, pair);
            },
        );
    }
    replay_weighted_upper(
        &gpm::temporal_const3_upper(CHAIN_SBCOL),
        "086a40a7c2454bd58737bbdc23e87c4099d0f65032b2a2ea9ee81b310b9f0a34",
        |_, [base, middle], _, units| {
            let mv = |id, dx_16| {
                Some(SpatialTranslation {
                    source: ReferenceSource::Coded(id),
                    poc: 0,
                    slot: 0,
                    dx_16,
                    dy_16: 0,
                })
            };
            for (x, dx) in [(12, 28), (16, 20)] {
                assert_eq!(
                    units.subblock_at(x, 0).unwrap().vectors,
                    [mv(base, dx), None]
                );
            }
            assert_eq!(
                units.subblock_at(32, 0).unwrap().vectors,
                [mv(base, -12), mv(middle, -12)]
            );
        },
    );
}

#[test]
fn temporal_affine_replay_keeps_single_list_and_distinct_layer_sources() {
    use gpm::TemporalAffine::{self, Amvp, Const2, Const4};

    for (case, hash) in TemporalAffine::VTM {
        replay_weighted_upper(&case.upper(true), hash, |i, [base, middle], _, units| {
            if i != 2 {
                return;
            }
            let mv = |id, slot, dx_16, dy_16| {
                Some(SpatialTranslation {
                    source: ReferenceSource::Coded(id),
                    poc: 0,
                    slot,
                    dx_16,
                    dy_16,
                })
            };
            let at = |x, y| units.subblock_at(x, y).unwrap().vectors;
            match case {
                Const2 => {
                    assert_eq!(at(0, 40), [None, mv(base, 0, 16, 16)]);
                    assert_eq!(at(28, 52), [None, mv(base, 0, 16, 112)]);
                }
                Const4 => {
                    assert_eq!(at(16, 16), [mv(base, 0, 16, -96); 2]);
                    assert_eq!(at(28, 28), [mv(base, 0, 16, 96); 2]);
                }
                Amvp => {
                    let l1 = mv(middle, 1, 0, 0);
                    assert_eq!(at(0, 0), [mv(base, 0, 20, 128), l1]);
                    assert_eq!(at(28, 28), [mv(base, 0, 16, 132), l1]);
                }
            }
        });
    }
}

#[test]
fn mixed_prof_replay_keeps_both_sources_in_coded_grid_order() {
    use gpm::MixedProf;

    for (case, [_, hash], _) in MixedProf::VTM {
        replay_weighted_upper(&case.upper(false), hash, |i, [base, middle], _, units| {
            if i != 2 {
                return;
            }
            let sources = if case == MixedProf::WeightedL0 {
                [middle, base]
            } else {
                [base, middle]
            };
            let (left, top) = if case == MixedProf::CroppedL1 {
                (2, 4)
            } else {
                (0, 0)
            };
            for (pos, dy_16) in [(16, -96), (28, 96)] {
                let sub = units.subblock_at(pos - left, pos - top).unwrap();
                assert_eq!(
                    sub.vectors,
                    sources.map(|id| Some(SpatialTranslation {
                        source: ReferenceSource::Coded(id),
                        poc: 0,
                        slot: 0,
                        dx_16: 16,
                        dy_16,
                    }))
                );
            }
        });
    }
}

fn spatial_vector(
    id: FrameId,
    poc: i32,
    slot: u8,
    dx_16: i32,
    dy_16: i32,
) -> Option<SpatialTranslation> {
    Some(SpatialTranslation {
        source: ReferenceSource::Coded(id),
        poc,
        slot,
        dx_16,
        dy_16,
    })
}

#[test]
fn spatial_prof_replay_keeps_the_previous_upper_picture_as_both_sources() {
    use gpm::SpatialProf;

    for (case, [_, hash], _) in SpatialProf::VTM {
        for data in [case.upper(false), case.direct_smvd(false)] {
            replay_weighted_upper(&data, hash, |i, [base, middle], previous, units| {
                if let Some(id) = previous {
                    let prior = spatial_vector(id, (i / 3) as i32 - 1, 0, 0, 0);
                    assert_eq!(
                        units.at(0, 0).unwrap().motion,
                        SpatialMotion::Translational([prior; 2])
                    );
                    return;
                }
                for (pos, dx, dy) in [(0, 2, 2), (28, -26, 30)] {
                    let native = spatial_vector(middle, 0, 1, dx, dy);
                    let scaled = spatial_vector(base, 0, 0, 0, 0);
                    assert_eq!(
                        units.subblock_at(pos, pos).unwrap().vectors,
                        case.pair(native, scaled)
                    );
                }
            });
        }
    }
}

#[test]
fn smvd_replays_both_direct_layers_at_slot_fourteen() {
    let (data, hash) = gpm::repeated_direct_smvd();
    replay_weighted_upper(&data, hash, |i, [base, middle], previous, units| {
        if let Some(id) = previous {
            let prior = spatial_vector(id, (i / 3) as i32 - 1, 0, 0, 0);
            assert_eq!(
                units.at(0, 0).unwrap().motion,
                SpatialMotion::Translational([prior; 2])
            );
            return;
        }
        let scaled = spatial_vector(base, 0, 14, 0, 0);
        assert_eq!(
            units.subblock_at(28, 28).unwrap().vectors,
            [scaled, spatial_vector(middle, 0, 14, -26, 30)]
        );
        assert_eq!(
            units.at(32, 32).unwrap().motion,
            SpatialMotion::Translational([scaled, spatial_vector(middle, 0, 14, -20, 24)])
        );
    });
}

#[test]
fn spatial_prof_replays_the_previous_upper_and_current_base_in_list_order() {
    for (case, [_, hash], _) in gpm::SpatialProf::LOCAL_VTM {
        replay_local_prof(case, &case.local_upper(false), hash, (0, 0));
    }
}

#[test]
fn temporal_amvp_replays_the_colocated_vector_on_the_scaled_list() {
    for (case, [_, hash], _) in gpm::SpatialProf::LOCAL_TEMPORAL_VTM {
        let scaled = if case == gpm::SpatialProf::L1 {
            (-24, 28)
        } else {
            (0, 0)
        };
        replay_local_prof(case, &case.local_temporal_upper(false), hash, scaled);
    }
}

fn replay_local_prof(case: gpm::SpatialProf, data: &[u8], hash: &str, scaled: (i32, i32)) {
    replay_weighted_upper(data, hash, |i, [base, _], previous, units| {
        let Some(id) = previous else { return };
        let poc = (i / 3) as i32;
        let (sx, sy) = if i == 5 { scaled } else { (0, 0) };
        let pair = |dx_16, dy_16| {
            case.pair(
                spatial_vector(id, poc - 1, 0, dx_16, dy_16),
                spatial_vector(base, poc, 0, sx, sy),
            )
        };
        if i == 5 {
            for (pos, dx, dy) in [(0, 2, 2), (28, -26, 30)] {
                assert_eq!(units.subblock_at(pos, pos).unwrap().vectors, pair(dx, dy));
            }
        } else {
            assert_eq!(units.at(0, 16).unwrap().motion, SpatialMotion::Geometric);
            assert_eq!(
                units.at(0, 0).unwrap().motion,
                SpatialMotion::Translational(pair(0, 0))
            );
        }
    });
}

#[test]
fn temporal_amvp_replays_distinct_short_term_and_inter_layer_colpic_vectors() {
    for (case, [_, hash], _) in gpm::SpatialProf::EXPORTED_VTM {
        replay_weighted_upper(
            &case.exported_upper(false),
            hash,
            |i, [base, _], previous, units| {
                let Some(id) = previous else { return };
                let (dx, dy) = match case {
                    gpm::SpatialProf::L0 => (24, -28),
                    gpm::SpatialProf::L1 => (-24, 28),
                };
                let poc = (i / 3) as i32;
                let pair = |x, y| {
                    case.pair(
                        spatial_vector(id, poc - 1, 0, x, y),
                        spatial_vector(base, poc, 0, -dx, -dy),
                    )
                };
                if i == 5 {
                    assert_eq!(
                        units.at(32, 32).unwrap().motion,
                        SpatialMotion::Translational(pair(dx, dy))
                    );
                } else {
                    for (pos, x, y) in [(0, 2, 2), (28, -26, 30)] {
                        assert_eq!(
                            units.subblock_at(pos, pos).unwrap().vectors,
                            pair(dx + x, dy + y)
                        );
                    }
                }
            },
        );
    }
}

#[test]
fn temporal_amvp_replays_a_shared_strp_without_copying_it_into_the_scaled_list() {
    for (case, [_, hash], _) in gpm::SpatialProf::SHARED_STRP_VTM {
        replay_weighted_upper(
            &case.shared_strp_upper(false),
            hash,
            |i, [base, _], previous, units| {
                let Some(id) = previous else { return };
                if i == 5 {
                    assert_eq!(
                        units.at(32, 32).unwrap().motion,
                        SpatialMotion::Translational([
                            spatial_vector(id, 0, 0, 24, -28),
                            spatial_vector(id, 0, 0, -24, 28),
                        ])
                    );
                } else {
                    let (dx, dy) = match case {
                        gpm::SpatialProf::L0 => (24, -28),
                        gpm::SpatialProf::L1 => (-24, 28),
                    };
                    let scaled = spatial_vector(base, 2, 0, 0, 0);
                    for (pos, x, y) in [(0, 2, 2), (28, -26, 30)] {
                        assert_eq!(
                            units.subblock_at(pos, pos).unwrap().vectors,
                            case.pair(spatial_vector(id, 1, 0, dx + x, dy + y), scaled)
                        );
                    }
                }
            },
        );
    }
}

#[test]
fn a_rejected_or_damaged_layer_cannot_publish_a_partial_chain() {
    let baseline = open("clean.vvc", ended(CHAIN));
    let mut cursor = playback().video();
    let first = ready(&mut cursor, &baseline, 1);
    let last = ready(&mut cursor, &baseline, 8);
    // Remove only CABAC bytes from the top VCL at POC 0. All three
    // pictures and both direct reference slots are still indexed.
    let damaged = [&CHAIN_MULTI[..592], &CHAIN_MULTI[607..]].concat();
    let mut scaled = scaled_affine_pairs();
    scaled.remove(512); // Last CABAC byte of layer 2 at POC 0.
    let truncated = without_hashes(&scaled);
    let [shifted, shifted_smvd] =
        [false, true].map(|enabled| without_hashes(&gpm::shifted_spatial_prof(enabled)));
    let temporal = without_hashes(&gpm::shifted_temporal_dual_ciip_upper(true));
    for (bad, failed, reason) in [
        (
            shifted_smvd.as_slice(),
            2,
            Some("multiple inter-layer prediction tools"),
        ),
        (
            shifted.as_slice(),
            2,
            Some("multiple inter-layer prediction tools"),
        ),
        (
            temporal.as_slice(),
            2,
            Some("multiple inter-layer prediction tools"),
        ),
        (truncated.as_slice(), 1, None),
        (damaged.as_slice(), 2, None),
    ] {
        let session = open("limits.vvc", ended(&[bad, CHAIN].concat()));
        let frames = assemblies(&session).unwrap().frames();
        for i in [1, 2, 8] {
            let DecodeState::Undecodable { missing_prereq, .. } = select(&mut cursor, &session, i)
            else {
                panic!("leaked a partial output at PU {i}")
            };
            assert_eq!(missing_prereq.frame_id(), frames[failed].record);
            let cause =
                yams_diagnostics::find_source::<codec_vvc::decode::DecodeError>(&missing_prereq);
            if let Some(expected) = reason {
                assert_eq!(missing_prereq.stage(), "picture.preflight");
                assert!(matches!(
                    cause,
                    Some(codec_vvc::decode::DecodeError::Unsupported(found)) if *found == expected
                ));
            } else {
                assert_eq!(missing_prereq.stage(), "picture.decode");
                assert!(matches!(
                    cause,
                    Some(codec_vvc::decode::DecodeError::Backend(_))
                ));
            }
        }
        // The first delayed display targets the middle layer and
        // is triggered by a later AU. The failed PU remains the cause.
        let graph = session.presentation();
        let event = &graph.displays()[0];
        assert_eq!(event.target, Ok(graph.pictures()[1].id));
        let trigger = graph.action(event.trigger).unwrap().record;
        assert_eq!(trigger, frames[7].record);
        assert!(matches!(
            cursor.decode_selection(&session, trigger, VideoSelection::Display(event.id), || false),
            DecodeState::Undecodable { missing_prereq, .. }
                if missing_prereq.frame_id() == frames[failed].record
        ));
        assert_eq!(ready(&mut cursor, &session, 10), first);
        assert_eq!(ready(&mut cursor, &session, 17), last);
    }
    // Damage only layer 2's CABAC payload at POC 1. The error remains on
    // that physical record even when selecting layer 3 or the following AU.
    let session = open(
        "damage.vvc",
        ended(&[&CHAIN[..798], &CHAIN[807..], CHAIN].concat()),
    );
    let frames = assemblies(&session).unwrap().frames();
    assert_eq!(ready(&mut cursor, &session, 1), first);
    for i in [5, 4, 8, 7] {
        let DecodeState::Undecodable { missing_prereq, .. } = select(&mut cursor, &session, i)
        else {
            panic!("PU {i} accepted a damaged dependency")
        };
        assert_eq!(missing_prereq.frame_id(), frames[4].record);
        assert!(matches!(
            yams_diagnostics::find_source::<codec_vvc::decode::DecodeError>(&missing_prereq),
            Some(codec_vvc::decode::DecodeError::Backend(_))
        ));
    }
    assert_eq!(ready(&mut cursor, &session, 1), first);
    assert_eq!(ready(&mut cursor, &session, 17), last);
}

#[test]
fn mixed_prediction_replays_sparse_layers_and_keeps_both_motion_sources() {
    let s = open("mixed.vvc", ended(MIXED_ILRP));
    let frames = assemblies(&s).unwrap().frames();
    let mut cursor = playback().video();
    let mut count = [0; 2];
    let mut images = Vec::new();
    for i in [1, 3, 4, 5, 6] {
        let DecodeState::Ready(image) = select(&mut cursor, &s, i) else {
            panic!("PU {i} not ready")
        };
        assert!(image.picture_hash.as_ref().is_some_and(|h| h.is_verified()));
        assert_eq!(image.planes, ready(&mut playback().video(), &s, i));
        let map = image.blocks.as_ref().unwrap();
        for cu in map.coding_units().unwrap().visible() {
            if let SpatialMotion::Translational(list) = cu.motion {
                for mv in list.into_iter().flatten() {
                    let ReferenceSource::Coded(id) = mv.source else {
                        panic!()
                    };
                    if i == 3 {
                        let source = match (mv.poc, id) {
                            (0, id) if id == frames[1].record => 0,
                            (4, id) if id == frames[2].record => 1,
                            _ => panic!("misbound reference {mv:?}"),
                        };
                        count[source] += 1;
                    } else if i > 3 {
                        assert_ne!(id, frames[0].record);
                        assert_ne!(id, frames[2].record);
                    }
                }
            }
        }
        images.push(image.planes);
    }
    assert_eq!(count, [5, 4]);
    // Full VTM -p 1 -t 4 output, including all three planes in display order.
    let mut hash = Sha256::new();
    for (event, position) in s.presentation().displays().iter().zip([0, 3, 2, 4, 1]) {
        let DecodeState::Ready(frame) = cursor.decode_selection(
            &s,
            frames[6].record,
            VideoSelection::Display(event.id),
            || false,
        ) else {
            panic!()
        };
        assert_eq!(frame.planes, images[position]);
        for plane in frame.planes.as_u16().unwrap() {
            for sample in plane {
                hash.update(sample.to_le_bytes());
            }
        }
    }
    assert_eq!(
        format!("{:x}", hash.finalize()),
        "5e89d2179b3f16e3c83956950bcbc1ddc261aedc2ca4df52ad3d6fb2319715ca"
    );
}

#[test]
fn temporal_prediction_replays_a_fresh_layer_history_after_a_new_cvs() {
    let s = open("temporal.vvc", [TMVP_LOCAL, TMVP_LOCAL].concat());
    let frames = assemblies(&s).unwrap().frames();
    assert_eq!(frames.len(), 12);
    let mut cursor = playback().video();
    for base in [0, 6, 0] {
        for i in 1..=5 {
            let index = base + i;
            let DecodeState::Ready(image) = select(&mut cursor, &s, index) else {
                panic!("PU {index}")
            };
            assert!(image.picture_hash.as_ref().is_some_and(|h| h.is_verified()));
            assert_eq!(image.planes, ready(&mut playback().video(), &s, index));
            if i == 4 {
                let first = image
                    .blocks
                    .as_ref()
                    .unwrap()
                    .coding_units()
                    .unwrap()
                    .visible()
                    .next()
                    .unwrap();
                let SpatialMotion::Translational([Some(l0), Some(l1)]) = first.motion else {
                    panic!()
                };
                assert_eq!((l0.poc, l0.dx_16, l1.poc, l1.dx_16), (0, 72, 2, -72));
                assert_eq!(l0.source, ReferenceSource::Coded(frames[base + 1].record));
                assert_eq!(l1.source, ReferenceSource::Coded(frames[base + 3].record));
            }
        }
    }
}

#[test]
fn mixed_subblock_replay_preserves_the_cu_and_its_verified_pixels() {
    let s = open(
        "subblocks.vvc",
        [
            TMVP_SUBBLOCK,
            TMVP_GRID,
            TMVP_SB_ILRP,
            TMVP_SB_L0,
            TMVP_SB_MER,
            TMVP_SB_QUARTER,
            TMVP_SB_SPLIT,
        ]
        .concat(),
    );
    let mut cursor = playback().video();
    // A cold seek consumes earlier PUs without collecting their block maps.
    // Seek back across all seven CVSs after the in-order decode.
    for i in (1..70)
        .step_by(2)
        .chain([37, 23, 45, 59, 69, 5, 19, 39, 49, 55, 65])
    {
        let DecodeState::Ready(image) = select(&mut cursor, &s, i) else {
            panic!("PU {i}");
        };
        assert!(image.picture_hash.as_ref().is_some_and(|h| h.is_verified()));
        assert_eq!(image.planes, ready(&mut playback().video(), &s, i));
        let (pos, size) = match i {
            5 => ((0, 64), (64, 32)),
            19 => ((64, 16), (32, 16)),
            23 | 33 => ((32, 0), (16, 8)),
            37 => ((72, 0), (8, 32)),
            45 => ((16, 0), (16, 8)),
            55 | 59 | 65 => ((0, 0), (64, 64)),
            _ => continue,
        };
        let units = image.blocks.as_ref().unwrap().coding_units().unwrap();
        let cu = units
            .visible()
            .find(|cu| (cu.coded_rect.x, cu.coded_rect.y) == pos)
            .unwrap();
        assert_eq!((cu.coded_rect.width, cu.coded_rect.height), size);
        assert_eq!(cu.motion, SpatialMotion::Subblock);
        let cell = units.subblock_at(pos.0, pos.1).unwrap();
        assert_eq!(cell.unit_id, cu.unit_id);
        assert_eq!((cell.coded_rect.x, cell.coded_rect.y), pos);
        if i == 65 {
            // The selected slots belong to the current CVS, including
            // the hidden inter-layer picture with the same POC.
            let frames = assemblies(&s).unwrap().frames();
            let source = |i: usize| Some(ReferenceSource::Coded(frames[i].record));
            let at = |x| {
                units
                    .subblock_at(x, 0)
                    .unwrap()
                    .vectors
                    .map(|mv| mv.map(|v| v.source))
            };
            assert_eq!(at(31), [None, source(64)]);
            assert_eq!(at(32), [source(61), source(64)]);
            assert!(units.subblock_at(96, 0).is_none());
        }
        if i >= 23 {
            assert_eq!((cu.skip, cu.merge), (i == 45, true));
        }
    }
}

#[test]
fn delayed_display_uses_the_deblocked_picture_and_its_descendants() {
    // VTM -p 1 -t 4, 10-bit LE. In the six-AU pair only the last
    // picture changes. Its ordinary merge either has a fractional
    // motion vector or refers back to the subblock picture at POC 3.
    for (data, count, expected) in [
        (
            TMVP_SB_SPLIT,
            5,
            "c9d8961c4d4c7217ae462638c738946cedff4e6238a84c19611713c96b6c63f5",
        ),
        (
            TMVP_SB_PRECISION,
            6,
            "33f5be74e2fa14be5d7a84c15e350645a02f56440ed2596a07b33ec90eea1481",
        ),
        (
            TMVP_SB_FOLLOW,
            6,
            "ad108790388fd2d5e08d3662f7b0bf20b52d2ed52db7b2a1bca8e2b9b91b5cfb",
        ),
    ] {
        let s = open("subblock-filter.vvc", ended(data));
        let frames = assemblies(&s).unwrap().frames();
        let events = s.presentation().displays();
        assert_eq!((frames.len(), events.len()), (2 * count, count));
        let mut cursor = playback().video();
        let mut hash = Sha256::new();
        for (event, i) in events.iter().zip([1, 7, 5, 9, 3, 11]) {
            let DecodeState::Ready(image) = cursor.decode_selection(
                &s,
                frames[2 * count - 1].record,
                VideoSelection::Display(event.id),
                || false,
            ) else {
                panic!("PU {i}");
            };
            assert!(image.picture_hash.as_ref().is_some_and(|h| h.is_verified()));
            assert_eq!(image.planes, ready(&mut playback().video(), &s, i));
            for plane in image.planes.as_u16().unwrap() {
                for sample in plane {
                    hash.update(sample.to_le_bytes());
                }
            }
        }
        assert_eq!(format!("{:x}", hash.finalize()), expected);
        if count == 6 {
            // Seek backwards first to force both a cold restart and a
            // sequential POC 3 → 5 decode on the same cursor.
            let _ = ready(&mut cursor, &s, 9);
            let DecodeState::Ready(image) = select(&mut cursor, &s, 11) else {
                panic!()
            };
            let first = image
                .blocks
                .as_ref()
                .unwrap()
                .coding_units()
                .unwrap()
                .visible()
                .next()
                .unwrap();
            let SpatialMotion::Translational(motion) = first.motion else {
                panic!()
            };
            let expected = if data == TMVP_SB_FOLLOW {
                [(2, 5, 0, 0, 10), (2, 3, 0, 0, 9)]
            } else {
                [(0, 4, 72, -2, 3), (0, 5, -32, 0, 10)]
            };
            for (mv, (slot, poc, x, y, id)) in motion.iter().zip(expected) {
                let mv = mv.unwrap();
                assert_eq!((mv.slot, mv.poc, mv.dx_16, mv.dy_16), (slot, poc, x, y));
                assert_eq!(mv.source, ReferenceSource::Coded(frames[id].record));
            }
        }
    }
}

#[test]
fn mixed_tmvp_replays_actual_slots_and_recovers_after_an_upper_layer_subblock() {
    use codec_vvc::decode::DecodeError;
    let s = open(
        "temporal-merge.vvc",
        [TMVP_SB_PROJECTION, TMVP_MIXED].concat(),
    );
    let frames = assemblies(&s).unwrap().frames();
    assert_eq!(frames.len(), 22);
    let mut cursor = playback().video();
    // A cold jump to POC 5 must report an earlier projection failure
    // in the upper PU of POC 3 until that grid can be decoded exactly.
    for i in [1, 3, 5, 7] {
        assert_eq!(
            ready(&mut cursor, &s, i),
            ready(&mut playback().video(), &s, i)
        );
    }
    let supported = matches!(
        select(&mut playback().video(), &s, 9),
        DecodeState::Ready(_)
    );
    let check = |cursor: &mut VideoCursor, i| {
        let state = select(cursor, &s, i);
        if supported {
            let DecodeState::Ready(image) = state else {
                panic!("PU {i}")
            };
            assert!(image.picture_hash.as_ref().is_some_and(|h| h.is_verified()));
            return;
        }
        let DecodeState::Undecodable { missing_prereq, .. } = state else {
            panic!("expected subblock merge refusal for PU {i}");
        };
        assert_eq!(missing_prereq.frame_id(), frames[9].record);
        assert_eq!(missing_prereq.stage(), "picture.decode");
        assert_eq!(
            missing_prereq.summary(),
            "unsupported VVC reconstruction feature: mixed SbTMVP motion projection"
        );
        assert!(matches!(
            yams_diagnostics::find_source::<DecodeError>(&missing_prereq),
            Some(DecodeError::Unsupported("mixed SbTMVP motion projection"))
        ));
    };
    for i in [9, 11, 9] {
        check(&mut cursor, i);
        check(&mut playback().video(), i);
    }
    // The base is hidden by the OLS. Its own preview is rejected by
    // selection, before a decoder can try to display part of the AU.
    let DecodeState::Undecodable { missing_prereq, .. } = select(&mut cursor, &s, 8) else {
        panic!("hidden base supplied a standalone preview");
    };
    assert_eq!(missing_prereq.frame_id(), frames[8].record);
    assert_eq!(
        yams_diagnostics::DiagnosticReport::capture(&missing_prereq).code(),
        "video.selection.hidden"
    );
    // After failure a fresh replay can still reach the last good AU.
    assert_eq!(
        ready(&mut cursor, &s, 7),
        ready(&mut playback().video(), &s, 7)
    );
    check(&mut cursor, 11);
    // A new CVS reuses both POCs. The selected ILRP is always the base
    // in this AU, not ColPic, a same-layer picture or the old CVS.
    for i in [13, 15, 17, 19, 21, 17, 15] {
        let DecodeState::Ready(image) = select(&mut cursor, &s, i) else {
            panic!("PU {i}");
        };
        assert!(image.picture_hash.as_ref().is_some_and(|h| h.is_verified()));
        assert_eq!(image.planes, ready(&mut playback().video(), &s, i));
        let (list, slot, poc) = match i {
            15 => (1, 0, 4),
            17 => (0, 2, 2),
            _ => continue,
        };
        let first = image
            .blocks
            .as_ref()
            .unwrap()
            .coding_units()
            .unwrap()
            .visible()
            .next()
            .unwrap();
        assert_eq!((first.skip, first.merge), (i == 15, i == 15));
        let SpatialMotion::Translational(motion) = first.motion else {
            panic!()
        };
        assert!(motion[1 - list].is_none());
        let mv = motion[list].unwrap();
        assert_eq!((mv.slot, mv.poc, mv.dx_16, mv.dy_16), (slot, poc, 28, 0));
        assert_eq!(mv.source, ReferenceSource::Coded(frames[i - 1].record));
    }
    check(&mut cursor, 9);
}

#[test]
fn mmvd_failure_reports_the_upper_pu_and_does_not_seed_later_predictions() {
    use codec_vvc::decode::DecodeError;
    let s = open("mmvd.vvc", [MMVD_HPEL, MMVD_ILRP].concat());
    let frames = assemblies(&s).unwrap().frames();
    assert_eq!(frames.len(), 14);
    let mut cursor = playback().video();
    let _ = ready(&mut cursor, &s, 1);
    let rejected = |cursor: &mut VideoCursor, i| {
        let DecodeState::Undecodable { missing_prereq, .. } = select(cursor, &s, i) else {
            panic!("replayed mixed MMVD at picture {i}")
        };
        // The hidden base at index 2 was decoded successfully. The failing
        // CU belongs to index 3, even on a replay without CU maps.
        assert_eq!(missing_prereq.frame_id(), frames[3].record);
        assert_eq!(missing_prereq.stage(), "picture.decode");
        assert_eq!(
            missing_prereq.summary(),
            "unsupported VVC reconstruction feature: mixed inter-layer MMVD precision"
        );
        assert!(matches!(
            yams_diagnostics::find_source::<DecodeError>(&missing_prereq),
            Some(DecodeError::Unsupported("mixed inter-layer MMVD precision"))
        ));
        assert_eq!(
            yams_diagnostics::DiagnosticReport::capture(&missing_prereq).code(),
            "vvc.decoder"
        );
    };
    for i in [3, 4, 6, 5] {
        rejected(&mut cursor, i);
        rejected(&mut playback().video(), i);
    }
    // A fresh CVSS has the same active reference kinds but no CU selects
    // the failing pair. Hash all five decoded pictures in display order.
    let mut pictures = Vec::new();
    for i in [8, 10, 11, 12, 13] {
        let DecodeState::Ready(image) = select(&mut cursor, &s, i) else {
            panic!("PU {i}")
        };
        assert!(image.picture_hash.as_ref().is_some_and(|h| h.is_verified()));
        assert_eq!(image.planes, ready(&mut playback().video(), &s, i));
        pictures.push(image.planes);
    }
    let mut hash = Sha256::new();
    for pos in [0, 3, 2, 4, 1] {
        for plane in pictures[pos].as_u16().unwrap() {
            for sample in plane {
                hash.update(sample.to_le_bytes());
            }
        }
    }
    // VTM DecoderApp -p 1 -t 4, native 10-bit LE Y/Cb/Cr.
    assert_eq!(
        format!("{:x}", hash.finalize()),
        "ee4635a4f1cde4251e7f8d150cf058fc9f2eeef426ad18cc2199e04434e736f9"
    );
}

#[test]
fn mixed_mmvd_replay_uses_original_layer_records_on_either_list() {
    for (data, pos, slot, source, pocs, motion, skip) in [
        (
            MMVD_MIXED,
            (0, 0),
            1,
            [2, 1],
            [4, 0],
            [(-64, 0), (64, 0)],
            true,
        ),
        (
            MMVD_NATIVE,
            (0, 32),
            0,
            [1, 2],
            [0, 4],
            [(0, 64), (0, -64)],
            true,
        ),
        (
            MMVD_HISTORY,
            (8, 0),
            0,
            [1, 2],
            [0, 4],
            [(24, 0), (-24, 0)],
            false,
        ),
    ] {
        let s = open("mmvd.vvc", ended(data));
        let frames = assemblies(&s).unwrap().frames();
        let mut cursor = playback().video();
        // A cold seek to the last prerequisite chain decodes POC 4 without a map.
        let last = ready(&mut cursor, &s, 6);
        let DecodeState::Ready(image) = select(&mut cursor, &s, 3) else {
            panic!()
        };
        assert!(image.picture_hash.as_ref().is_some_and(|h| h.is_verified()));
        let side = if data == MMVD_NATIVE { 64 } else { 96 };
        assert_eq!((image.width(), image.height()), (side, side));
        let cu = image
            .blocks
            .as_ref()
            .unwrap()
            .coding_units()
            .unwrap()
            .visible()
            .find(|cu| (cu.coded_rect.x, cu.coded_rect.y) == pos)
            .unwrap();
        assert_eq!((cu.skip, cu.merge), (skip, true));
        let SpatialMotion::Translational([Some(l0), Some(l1)]) = cu.motion else {
            panic!()
        };
        for (i, mv) in [l0, l1].into_iter().enumerate() {
            assert_eq!(mv.source, ReferenceSource::Coded(frames[source[i]].record));
            assert_eq!(
                (mv.slot, mv.poc, mv.dx_16, mv.dy_16),
                (slot, pocs[i], motion[i].0, motion[i].1)
            );
        }
        assert_eq!(image.planes, ready(&mut playback().video(), &s, 3));
        // POCs 2 and 1 depend on the native MMVD block at POC 4.
        // Both cold seeks reconstruct it without a block map.
        for i in [4, 5] {
            let DecodeState::Ready(cold) = select(&mut playback().video(), &s, i) else {
                panic!("PU {i}")
            };
            assert!(cold.picture_hash.as_ref().is_some_and(|h| h.is_verified()));
            assert_eq!(cold.planes, ready(&mut cursor, &s, i));
        }
        assert_eq!(last, ready(&mut cursor, &s, 6));
    }
}

#[test]
fn mixed_replay_cannot_resume_from_a_partial_au_after_upper_layer_failure() {
    // Truncate only the second PU's CABAC at POC 4, preserving its RPL
    // and suffix SEI. A fresh CVSS follows the three dependent pictures.
    let s = open(
        "mixed-error.vvc",
        [&MIXED_ILRP[..929], &MIXED_ILRP[952..], MIXED_ILRP].concat(),
    );
    let mut cursor = playback().video();
    let first = ready(&mut cursor, &s, 1);
    for i in [3, 4, 6, 5, 3] {
        assert!(matches!(
            select(&mut cursor, &s, i),
            DecodeState::Undecodable { .. }
        ));
    }
    assert_eq!(ready(&mut cursor, &s, 8), first);
    for i in [10, 11, 12, 13] {
        assert_eq!(
            ready(&mut cursor, &s, i),
            ready(&mut playback().video(), &s, i)
        );
    }
}

#[test]
fn cancelling_replay_with_a_pending_or_hidden_pu_allows_a_cold_retry() {
    for (data, start, retry) in [(GROUPED, 0, [1, 3, 2, 5]), (SCALED_ILRP, 1, [3, 5, 1, 3])] {
        let s = open("cancel.vvc", ended(data));
        let mut cursor = playback().video();
        let frames = assemblies(&s).unwrap().frames();
        let _ = ready(&mut cursor, &s, start);
        let second = VideoSelection::Picture(s.presentation().pictures()[retry[0]].id);
        let mut polls = 0;
        let state = cursor.decode_selection(&s, frames[retry[0]].record, second, || {
            polls += 1;
            polls >= 5
        });
        assert!(matches!(state, DecodeState::Undecodable { .. }));
        assert!(polls >= 5);
        for i in retry {
            assert_eq!(
                ready(&mut cursor, &s, i),
                ready(&mut playback().video(), &s, i)
            );
        }
    }
}

#[test]
fn a_hidden_suffix_replays_through_the_next_cvss_and_its_delayed_displays() {
    let control = open("control.vvc", ILRP.to_vec());
    let expected = [1, 3, 5].map(|i| ready(&mut playback().video(), &control, i));
    for delayed in [false, true] {
        let s = open("hidden.vvc", ended(&suffix::from_hidden(delayed)));
        let frames = assemblies(&s).unwrap().frames();
        assert_eq!(frames.len(), 12, "{:?}", s.diagnostics);
        let mut cursor = playback().video();
        // Warm traversal from the old anchor, then a seek from the new
        // IDR, which cannot supply the older suffix on its own.
        for i in [1, 3, 5, 7, 9, 11, 7, 9, 5, 11] {
            let DecodeState::Ready(image) = select(&mut cursor, &s, i) else {
                panic!("PU {i}, delayed={delayed}")
            };
            assert!(image.picture_hash.as_ref().is_some_and(|h| h.is_verified()));
            assert_eq!(image.planes, expected[(i % 6) / 2]);
            assert_eq!(image.planes, ready(&mut playback().video(), &s, i));
        }
        let graph = s.presentation();
        assert_eq!(graph.displays().len(), 6);
        for (i, event) in graph.displays().iter().enumerate() {
            let record = graph.action(event.trigger).unwrap().record;
            assert_eq!(record, frames[if i < 3 { 6 } else { 11 }].record);
            let selection = VideoSelection::Display(event.id);
            let DecodeState::Ready(image) =
                cursor.decode_selection(&s, record, selection, || false)
            else {
                panic!("display {i}, delayed={delayed}")
            };
            assert_eq!(image.planes, expected[i % 3]);
        }
    }
}

#[test]
fn a_suffix_producer_depends_on_every_pu_in_its_au() {
    // A's last upper PU supplies slot 1 to B's upper IDR. B's lower IDR
    // already supplied slot 0 to C by then. C must still start at A.
    // VTM 24.0 DecoderApp -p 1 -t 0: all 14 DPHs match.
    let upper = suffix::lmcs(&ILRP[430..448], 1, 1, 0);
    let lower = suffix::lmcs(&ILRP[221..239], 0, 0, 0);
    let bytes = [
        ILRP,
        &upper,
        &ILRP[..371],
        &lower,
        &ILRP[371..430],
        &ILRP[448..562],
        &ILRP[..221],
        &ILRP[239..],
    ]
    .concat();
    let s = open("chain.vvc", bytes);
    let frames = assemblies(&s).unwrap().frames();
    assert_eq!(frames.len(), 14);
    let mut cursor = playback().video();
    let expected = [1, 3, 5].map(|i| ready(&mut cursor, &s, i));
    for (i, original) in [(7, 0), (9, 0), (11, 1), (13, 2)] {
        let id = frames[i].record;
        assert_eq!(
            s.reference_lists(id).unwrap().replay_start(&s, id),
            Some(frames[0].record)
        );
        assert_eq!(ready(&mut cursor, &s, i), expected[original]);
        assert_eq!(ready(&mut playback().video(), &s, i), expected[original]);
    }
}

#[test]
fn a_temporal_switch_replays_only_the_delivered_layered_suffix() {
    let control = open("control.vvc", MIXED_ILRP.to_vec());
    let mut cursor = playback().video();
    for tid in [0, 2] {
        let mut bytes = suffix::temporal_switch(tid).concat();
        bytes.extend_from_slice(MIXED_ILRP);
        let s = open("switch.vvc", bytes);
        for i in [1, 3, 5, 6, 7, 8, 3, 8, 10, 12, 15] {
            if tid != 0 && (5..=8).contains(&i) {
                assert!(matches!(
                    select(&mut cursor, &s, i),
                    DecodeState::Undecodable { .. }
                ));
                continue;
            }
            let original = if i == 1 { 1 } else { (i - 2) % 7 };
            let expected = ready(&mut playback().video(), &control, original);
            assert_eq!(ready(&mut cursor, &s, i), expected);
            assert_eq!(ready(&mut playback().video(), &s, i), expected);
        }
    }
}

#[test]
fn an_upper_pu_failure_cannot_publish_a_lower_suffix_or_move_the_error_to_the_consumer() {
    // The last CVS replaces the damaged AU's suffix with its own prefix.
    let s = open(
        "damaged.vvc",
        [suffix::damaged_producer().as_slice(), ILRP].concat(),
    );
    let frames = assemblies(&s).unwrap().frames();
    assert_eq!(frames.len(), 18);
    let mut cursor = playback().video();
    let first = ready(&mut cursor, &s, 1);
    for i in [5, 7, 9, 11, 7] {
        let DecodeState::Undecodable { missing_prereq, .. } = select(&mut cursor, &s, i) else {
            panic!("PU {i}")
        };
        assert_eq!(missing_prereq.frame_id(), frames[5].record);
        assert!(matches!(
            yams_diagnostics::find_source::<codec_vvc::decode::DecodeError>(&missing_prereq),
            Some(codec_vvc::decode::DecodeError::Backend(_))
        ));
    }
    assert_eq!(ready(&mut cursor, &s, 13), first);
    assert_eq!(
        ready(&mut cursor, &s, 17),
        ready(&mut playback().video(), &s, 17)
    );
}

#[test]
fn cold_restart_uses_the_original_vps_and_prior_slots_when_the_same_id_is_redefined() {
    // The second CVSS has just an AUD, the two IDR PUs and hash SEIs.
    // The third CVSS reuses VPS 1 for a different layer dependency graph.
    let second = [&GROUPED[..7], &GROUPED[196..328], &GROUPED[482..]].concat();
    let bytes = [GROUPED, &second, ILRP].concat();
    let s = open("switch.vvc", bytes);
    let index = assemblies(&s).unwrap();
    let frames = index.frames();
    assert_eq!(frames.len(), 18, "{:?}", s.diagnostics);
    let vps = |i: usize| index.vvc_layered_restart(frames[i].record).unwrap().0;
    assert_eq!((vps(0), vps(6)), (SubUnitId(2), SubUnitId(2)));
    assert_eq!(vps(12), SubUnitId((frames[12].group.start + 2) as u32));
    let mut slots = index
        .vvc_restart_parameters(&frames[6])
        .map(|p| match p {
            VvcRestartParameter::Unit(id) => id.0,
            _ => panic!("no declaration"),
        })
        .collect::<Vec<_>>();
    slots.sort_unstable();
    assert_eq!(slots, [2, 3, 4, 5, 8, 9, 10]);
    let mut cursor = playback().video();
    let original = open("first.vvc", GROUPED.to_vec());
    let enhanced = open("last.vvc", ILRP.to_vec());
    for i in [7, 11, 13, 17, 6, 7, 8, 9, 10, 11, 1, 3, 15] {
        let control = if i < 12 { &original } else { &enhanced };
        assert_eq!(
            ready(&mut cursor, &s, i),
            ready(&mut playback().video(), control, i % 6)
        );
    }
}

#[test]
fn a_delayed_display_across_a_layered_to_independent_switch_uses_the_old_producer() {
    // OLS zero of the next VPS selects layer 0 only. Its CVSS bumps all
    // six pictures of the preceding dual-output CVSS.
    let b = include_bytes!("../../../../codec/vvc/tests/vtm-ols.vvc");
    let next = [&b[..13], &[0xe5], &b[14..389], &b[748..848], &b[941..1036]].concat();
    let s = open("switch.vvc", ended(&[GROUPED, &next, ILRP].concat()));
    let frames = assemblies(&s).unwrap().frames();
    assert_eq!(frames.len(), 15, "{:?}", s.diagnostics);
    let grouped = open("dual.vvc", GROUPED.to_vec());
    let enhanced = open("enhanced.vvc", ILRP.to_vec());
    let independent = sequential(VTM);
    let mut cursor = playback().video();
    for i in [0, 1, 6, 8, 10, 14, 5, 6, 1, 10] {
        let expected = match i {
            0..6 => ready(&mut playback().video(), &grouped, i),
            6..9 => independent[i - 6].clone(),
            _ => ready(&mut playback().video(), &enhanced, i - 9),
        };
        assert_eq!(ready(&mut cursor, &s, i), expected);
    }
    let graph = s.presentation();
    for event in graph.displays().iter().take(6) {
        let i = event.target.unwrap().0 as usize;
        assert_eq!(event.trigger, graph.pictures()[6].producer);
        let selection = VideoSelection::Display(event.id);
        let DecodeState::Ready(image) =
            cursor.decode_selection(&s, frames[6].record, selection, || false)
        else {
            panic!("failed to replay display {i} across an OLS switch");
        };
        assert_eq!(image.planes, ready(&mut playback().video(), &grouped, i));
    }
}

#[test]
fn later_pu_failure_cannot_publish_the_first_pu_or_reuse_its_checkpoint() {
    // Drop CABAC bytes in one PU of the indexed AU at POC 1. The user
    // can select either layer, but the failure belongs to the damaged PU.
    let mut cursor = playback().video();
    for (start, end, failed) in [(668, 681, 2), (764, 779, 3)] {
        let s = open(
            "broken.vvc",
            [&GROUPED[..start], &GROUPED[end..], ILRP].concat(),
        );
        let good = ready(&mut cursor, &s, 1);
        for i in [2, 3, 5, 4, 2] {
            let DecodeState::Undecodable { missing_prereq, .. } = select(&mut cursor, &s, i) else {
                panic!("PU {i}")
            };
            assert_eq!(
                missing_prereq.frame_id(),
                assemblies(&s).unwrap().frames()[failed].record
            );
            assert_eq!(
                missing_prereq.summary(),
                "Could not reconstruct VVC picture"
            );
            assert!(matches!(
                yams_diagnostics::find_source::<codec_vvc::decode::DecodeError>(&missing_prereq),
                Some(codec_vvc::decode::DecodeError::Backend(_))
            ));
        }
        assert_eq!(ready(&mut cursor, &s, 1), good);
        assert_eq!(
            ready(&mut cursor, &s, 7),
            ready(
                &mut playback().video(),
                &open("recover.vvc", ILRP.to_vec()),
                1
            )
        );
    }
}

#[test]
fn unsupported_layer_preflight_names_the_rejected_pu_across_dependent_pictures() {
    use codec_vvc::decode::DecodeError;
    // Seven PUs in the first CVS, followed by three complete two-layer AUs.
    let s = open("scaled.vvc", ended(&[SPATIAL, ILRP].concat()));
    let frames = assemblies(&s).unwrap().frames();
    assert_eq!(frames.len(), 13, "{:?}", s.diagnostics);
    let control = open("recover.vvc", ILRP.to_vec());
    let mut cursor = playback().video();
    for i in [5, 1, 3, 6] {
        let DecodeState::Undecodable { missing_prereq, .. } = select(&mut cursor, &s, i) else {
            panic!("decoded an unsupported enhancement PU {i}")
        };
        assert_eq!(missing_prereq.frame_id(), frames[1].record);
        assert_eq!(missing_prereq.stage(), "picture.preflight");
        assert!(matches!(
            yams_diagnostics::find_source::<DecodeError>(&missing_prereq),
            Some(DecodeError::Unsupported("reference picture resampling"))
        ));
        assert!(s.reference_lists(frames[i].record).is_some());
        assert_eq!(
            ready(&mut cursor, &s, 8),
            ready(&mut playback().video(), &control, 1)
        );
    }
}
