//! VTM 24.0, actual dual-output and hidden-base OLSs with equal POCs.
use super::*;
use analyzer_core::ReferenceSource;
use analyzer_playback::model::SpatialMotion;

const GROUPED: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-grouped.vvc");
const ILRP: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-ilrp.vvc");
const SCALED_ILRP: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-scaled-ilrp.vvc");
const MIXED_ILRP: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-mixed-ilrp.vvc");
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
    // Only the second PU at POC 1 has truncated CABAC. The AU is indexed.
    let s = open(
        "broken.vvc",
        [&GROUPED[..764], &GROUPED[779..], ILRP].concat(),
    );
    let mut cursor = playback().video();
    let good = ready(&mut cursor, &s, 1);
    for i in [2, 3, 5, 4, 2] {
        assert!(
            matches!(select(&mut cursor, &s, i), DecodeState::Undecodable { .. }),
            "PU {i}"
        );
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
    let scaled = open("scaled.vvc", ended(SPATIAL));
    assert!(matches!(
        select(&mut cursor, &scaled, 1),
        DecodeState::Undecodable { .. }
    ));
}
