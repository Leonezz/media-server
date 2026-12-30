//! Whole-picture comparisons through the installed preview providers. The
//! reference decodes use AVM 1.0.0 and FFmpeg at native depth. These tests
//! additionally exercise container offsets, restart points and display identity.
use std::path::Path;

use analyzer_core::AnalysisSession;
use analyzer_decode::playback;
use analyzer_inputs::{
    Inputs,
    demo::{Av2SampleEntryKind, build_av2_mp4, build_av2_repeat_ivf},
};
use analyzer_playback::{DecodeState, DecodedVideoFrame, PlaneLayout, VideoSelection};
use codec_vvc::{VvcNalUnit, VvcNaluHeader, VvcNaluType};
use sha2::{Digest, Sha256};
use tokio_util::bytes::Bytes;
use wire_codec::WireEncode;

#[path = "elementary/av2_blocks.rs"]
mod av2_blocks;

#[path = "elementary/av2_chroma.rs"]
mod av2_chroma;

#[path = "elementary/av2_mlayer.rs"]
mod av2_mlayer;

#[path = "elementary/av2_mp4.rs"]
mod av2_mp4;

#[allow(dead_code)]
#[path = "../../inputs/tests/mpegts/vvc_fixture.rs"]
mod vvc_fixture;

use analyzer_inputs::demo::edited_pair as pair;

const VVENC: &[u8] = include_bytes!("../../../codec/vvc/tests/vvenc-b.vvc");
const IVF: &[u8] = include_bytes!("../../inputs/tests/svt-av2.ivf");
const AV2_HASH: &str = "690eb0e77a4fa7811711cec21bac9980a44bec70eb4724a131598876d8055ba0";

fn open(name: &str, data: impl Into<Bytes>) -> AnalysisSession {
    Inputs::from_bytes(name, data.into(), Some(Path::new(name))).unwrap()
}

fn ready(state: DecodeState) -> DecodedVideoFrame {
    let DecodeState::Ready(frame) = state else {
        panic!("Expected an exact picture, got {state:?}");
    };
    frame
}

fn digest(hash: &mut Sha256, frame: &DecodedVideoFrame, depth: u8) {
    assert_eq!((frame.width(), frame.height()), (128, 96));
    assert_eq!(frame.source_bit_depth(), depth);
    assert_eq!(frame.layout(), PlaneLayout::Yuv420);
    if depth == 8 {
        for plane in frame.planes.as_u8().unwrap() {
            hash.update(plane);
        }
    } else {
        for plane in frame.planes.as_u16().unwrap() {
            for sample in plane {
                hash.update(sample.to_le_bytes());
            }
        }
    }
}

fn verify(s: &AnalysisSession, count: usize, depth: u8, expected: &str) {
    let graph = s.presentation();
    assert_eq!(graph.displays().len(), count);
    let mut cursor = playback().video();
    let mut hash = Sha256::new();
    let mut cold = Sha256::new();
    for event in graph.displays().iter() {
        let trigger = graph.action(event.trigger).unwrap().record;
        let target = graph.picture(event.target.unwrap()).unwrap();
        let producer = graph.action(target.producer).unwrap().record;
        let display = VideoSelection::Display(event.id);
        let frame = ready(cursor.decode_selection(s, trigger, display, || false));
        assert_eq!(frame.pts_ms, s.frame(producer).unwrap().pts_ms);
        digest(&mut hash, &frame, depth);

        // An independent cursor seeks directly to the producer, even if a
        // subsequent record is responsible for the display.
        let picture = VideoSelection::Picture(target.id);
        let fresh = ready(
            playback()
                .video()
                .decode_selection(s, producer, picture, || false),
        );
        digest(&mut cold, &fresh, depth);
        if producer != trigger {
            assert!(
                cursor
                    .decode_selection(s, producer, display, || false)
                    .frame()
                    .is_none()
            );
            assert!(
                cursor
                    .decode_selection(s, trigger, picture, || false)
                    .frame()
                    .is_none()
            );
        }
    }
    assert_eq!(format!("{:x}", hash.finalize()), expected);
    assert_eq!(format!("{:x}", cold.finalize()), expected);

    // A cancelled backwards seek must not reuse or commit a partial replay.
    let first = &graph.displays()[0];
    let record = graph.action(first.trigger).unwrap().record;
    let selection = VideoSelection::Display(first.id);
    assert!(
        cursor
            .decode_selection(s, record, selection, || true)
            .frame()
            .is_none()
    );
    ready(cursor.decode_selection(s, record, selection, || false));
}

#[test]
fn vtm_annex_b_and_discontiguous_ts_nals_have_identical_native_samples() {
    for session in [
        open("input.vvc", vvc_fixture::VTM),
        open("input.ts", vvc_fixture::crossing()),
    ] {
        verify(
            &session,
            3,
            10,
            "4c6b867b466d668946f6f3d57544be145afb9ea1c8596eed7d3e12b33b262c4a",
        );
        for p in session.presentation().pictures().iter() {
            let record = session.presentation().action(p.producer).unwrap().record;
            let got = ready(playback().video().decode_selection(
                &session,
                record,
                VideoSelection::Picture(p.id),
                || false,
            ));
            assert!(
                got.picture_hash
                    .as_ref()
                    .is_some_and(|hash| hash.is_verified())
            );
            let blocks = got.blocks.unwrap();
            let units = blocks.coding_units().unwrap();
            assert_eq!(units.visible().count(), [27, 8, 7][p.id.0 as usize]);
            let cu = units.at(0, 0).unwrap();
            assert_eq!(
                cu.unit_id,
                session.picture_references(record).unwrap().slices[0].sub_unit_id
            );
            assert_eq!(blocks.region_at(0, 0).unwrap().unit, Some(cu.unit_id));
            assert!(got.block_error.is_none());
            assert!(blocks.motion_grid().is_none() && blocks.regions().is_none());
            if p.id.0 == 0 {
                assert_eq!((cu.qt_depth, cu.mtt_depth, cu.intra_mode), (2, 2, Some(0)));
                assert_eq!((cu.qp_y, cu.slice_qp_y), (36, 36));
            }
        }
    }
}

#[test]
fn vvc_cropped_coding_units_keep_exact_motion_and_source_slices() {
    use analyzer_core::ReferenceSource;
    use analyzer_playback::model::{CodingMode, SpatialMotion};

    let data = include_bytes!("../../../codec/vvc/tests/vvenc-cu.vvc");
    let session = open("cropped.vvc", data.as_slice());
    let graph = session.presentation();
    let mut cursor = playback().video();
    let mut seen = Vec::new();
    for picture in graph.pictures().iter() {
        let record = graph.action(picture.producer).unwrap().record;
        let refs = session.picture_references(record).unwrap();
        seen.push(refs.poc);
        let image = ready(cursor.decode_selection(
            &session,
            record,
            VideoSelection::Picture(picture.id),
            || false,
        ));
        assert!(image.picture_hash.as_ref().is_some_and(|h| h.is_verified()));
        let map = image.blocks.as_ref().unwrap();
        let g = map.picture_geometry();
        assert_eq!((g.coded_width, g.coded_height), (192, 96));
        assert_eq!((g.crop.width, g.crop.height), (188, 90));
        let units = map.coding_units().unwrap();
        let mut area = 0;
        for cu in units.visible() {
            let r = cu.rect;
            assert!(r.x + r.width <= image.width() && r.y + r.height <= image.height());
            assert_eq!(units.at(r.x, r.y), Some(cu));
            assert_eq!(units.at(r.x + r.width - 1, r.y + r.height - 1), Some(cu));
            assert_eq!(cu.unit_id, refs.slices[cu.slice_index].sub_unit_id);
            area += r.width * r.height;
        }
        assert_eq!(area, image.width() * image.height());
        assert!(units.at(188, 0).is_none() && units.at(0, 90).is_none());
        assert_eq!(units.at(187, 89).unwrap().ctu_address, 1);
        if refs.poc == 3 {
            let first = units.at(0, 0).unwrap();
            assert_eq!(first.mode, CodingMode::Intra);
            assert_eq!((first.qp_y, first.slice_qp_y), (27, 22));
        }
        let (point, expected) = match refs.poc {
            0 => ((32, 0), [(1, 3, 288, 160), (0, 1, 384, 192)]),
            2 => ((96, 32), [(0, 1, 18, 42), (0, 3, -18, -42)]),
            _ => continue,
        };
        let cu = units.at(point.0, point.1).unwrap();
        let SpatialMotion::Translational(vectors) = cu.motion else {
            panic!("expected a translational B unit")
        };
        for (list, vector) in vectors.into_iter().enumerate() {
            let mv = vector.unwrap();
            assert_eq!((mv.slot, mv.poc, mv.dx_16, mv.dy_16), expected[list]);
            assert_eq!(
                refs.slices[cu.slice_index].source(list, mv.slot as usize),
                Some(mv.source)
            );
            let ReferenceSource::Coded(frame) = mv.source else {
                panic!("expected a coded reference")
            };
            assert_eq!(
                session.picture_references(frame).unwrap().poc,
                i64::from(mv.poc)
            );
        }
    }
    assert_eq!(seen, [3, 1, 0, 2, 5, 4]);
}

#[test]
fn vvc_thumbnail_skips_the_map_but_a_following_preview_collects_it() {
    let session = open("input.vvc", vvc_fixture::VTM);
    let mut cursor = playback().video();
    let graph = session.presentation();
    let producer = |i: usize| graph.action(graph.pictures()[i].producer).unwrap().record;
    let thumbnail = ready(cursor.decode_thumbnail(&session, producer(1), || false));
    assert!(thumbnail.blocks.is_none() && thumbnail.block_error.is_none());
    let preview =
        ready(cursor.decode_selection(&session, producer(2), VideoSelection::Default, || false));
    assert_eq!(
        preview
            .blocks
            .unwrap()
            .coding_units()
            .unwrap()
            .visible()
            .count(),
        7
    );
}

#[test]
fn a_vvc_hash_mismatch_is_exposed_separately_from_the_picture() {
    let mut input = vvc_fixture::VTM.to_vec();
    input[315] ^= 1;
    let s = open("input.vvc", input);
    let event = &s.presentation().displays()[0];
    let record = s.presentation().action(event.trigger).unwrap().record;
    let frame = ready(playback().video().decode_cancellable(&s, record, || false));
    assert!(matches!(
        frame.picture_hash,
        Some(analyzer_playback::PictureHashCheck::Compared {
            y: false,
            chroma: Some([true, true]),
            ..
        })
    ));
}

#[test]
fn reordered_vvenc_emits_delayed_b_pictures_only_at_observed_output_points() {
    let open_stream = open("input.vvc", VVENC);
    assert_eq!(open_stream.presentation().displays().len(), 7);
    let mut bytes = VVENC.to_vec();
    let eob = VvcNalUnit::try_new(VvcNaluHeader::new(VvcNaluType::EobNut), Bytes::new()).unwrap();
    bytes.extend_from_slice(&[0, 0, 0, 1]);
    bytes.extend(eob.encode_to_vec().unwrap());
    verify(
        &open("complete.vvc", bytes),
        12,
        10,
        "46caa97a9ed943e4864d0bed516c34bb06b663575883802a6d84466d9c5cc570",
    );
}

#[test]
fn av2_imported_keys_survive_cold_seek_and_sef_replay() {
    // The last SEF of each RAS example displays the initial hidden OLK.
    // The two hidden tiles differ, with identical switching and P pictures.
    let cases: &[(&[u8], usize, &str)] = &[
        (
            include_bytes!("../../../codec/av2/tests/data/avm-ras-inter-71.obu"),
            3,
            "254183cfd7f3da637b8e99a6e0da018c753264a8e079a1c22016b52cbcb023be",
        ),
        (
            include_bytes!("../../../codec/av2/tests/data/avm-ras-inter-113.obu"),
            3,
            "a13deec310855bef1b717e0ea1f0da88bda37fff159e7659486dc92d28f01fdc",
        ),
        (
            include_bytes!("../../../codec/av2/tests/data/avm-olk-import-long.obu"),
            4,
            "cc7a266a812a4f02c5df8008680d5e23d72f374ffd9a4efdef76b46f5437adb6",
        ),
        (
            include_bytes!("../../../codec/av2/tests/data/avm-multi-hidden-sef.obu"),
            2,
            "c2f335e5878f512ffc534a4e1458e4a764d98e57c67048a7b5f95a6dca8baf1a",
        ),
    ];
    for &(data, count, expected) in cases {
        let s = open("import.obu", Bytes::from_static(data));
        let graph = s.presentation();
        assert_eq!(graph.displays().len(), count, "{expected}");
        let first = graph.action(graph.pictures()[0].producer).unwrap().record;
        let mut hot = playback().video();
        let mut hash = Sha256::new();
        for event in graph.displays() {
            let trigger = graph.action(event.trigger).unwrap().record;
            assert_eq!(s.nearest_restart_before(trigger), Some(first));
            let view = VideoSelection::Display(event.id);
            let actual = ready(hot.decode_selection(&s, trigger, view, || false));
            let cold = ready(
                playback()
                    .video()
                    .decode_selection(&s, trigger, view, || false),
            );
            assert_eq!(actual.planes.as_u8(), cold.planes.as_u8());
            for plane in actual.planes.as_u8().unwrap() {
                hash.update(plane);
            }
        }
        assert_eq!(format!("{:x}", hash.finalize()), expected);
    }
}

#[path = "../../../codec/av2/tests/support/local_ras.rs"]
mod local_ras;

enum RasScan {
    Coded(Option<usize>),
    Bridge,
}

fn verify_ras_replay(s: &AnalysisSession, hidden: usize) {
    verify_ras_outputs(
        s,
        hidden,
        [RasScan::Coded(None), RasScan::Coded(Some(hidden))],
        "96cd91f45f2a5aaee7624926f6dd506e307fd80a9bd6d72e186797c906457087",
    );
}

fn verify_ras_outputs(
    s: &AnalysisSession,
    hidden: usize,
    scans: [RasScan; 2],
    expected_hash: &str,
) {
    let graph = s.presentation();
    assert_eq!(graph.pictures().len(), hidden + 2);
    assert_eq!(graph.displays().len(), 2);
    let first = graph.action(graph.pictures()[0].producer).unwrap().record;
    let mut cursor = playback().video();
    let mut hash = Sha256::new();
    for (i, event) in graph.displays().iter().enumerate() {
        let trigger = graph.action(event.trigger).unwrap().record;
        assert_eq!(s.nearest_keyframe_before(trigger), None);
        assert_eq!(s.nearest_restart_before(trigger), Some(first));
        let selection = VideoSelection::Display(event.id);
        let hot = ready(cursor.decode_selection(s, trigger, selection, || false));
        let cold = ready(
            playback()
                .video()
                .decode_selection(s, trigger, selection, || false),
        );
        assert_eq!(hot.planes.as_u8(), cold.planes.as_u8());
        for plane in hot.planes.as_u8().unwrap() {
            hash.update(plane);
        }
        let picture = &graph.pictures()[hidden + i];
        assert_eq!(event.target, Ok(picture.id));
        let record = graph.action(picture.producer).unwrap().record;
        let result = cursor.scan_pictures(s, record, || false).unwrap();
        match scans[i] {
            RasScan::Bridge => {
                // A synthetic bridge has a reconstruction but no coded blocks.
                let error = result.unwrap_err();
                assert_eq!(error.stage(), "av2.blocks");
                assert_eq!(error.frame_id(), record);
            }
            RasScan::Coded(previous) => {
                let uses = result.unwrap();
                let usage = uses.iter().find(|u| u.picture == picture.id).unwrap();
                let expected = previous.map(|index| graph.pictures()[index].id);
                assert!(usage.references.iter().copied().eq(expected));
            }
        }
    }
    assert_eq!(format!("{:x}", hash.finalize()), expected_hash);
}

#[test]
fn av2_ras_replays_a_local_prediction_chain_only_with_known_sources() {
    for explicit in [false, true] {
        let bytes = local_ras::local_predictions_ras(explicit);
        let valid = open("local.obu", bytes[local_ras::RAS_CUT..].to_vec());
        verify_ras_replay(&valid, 3);
        let graph = valid.presentation();
        let mut cursor = playback().video();
        // Ask for the last hidden prediction first, then seek back to each
        // producer. The displayed RAS does not consume those references.
        for i in [2usize, 0, 1] {
            let picture = &graph.pictures()[i];
            let record = graph.action(picture.producer).unwrap().record;
            // Hidden reconstructions are available to analysis, never as
            // previews. Seeking backwards must not redirect them to RAS.
            assert!(matches!(
                cursor.decode_selection(
                    &valid,
                    record,
                    VideoSelection::Picture(picture.id),
                    || false
                ),
                DecodeState::Undecodable { .. }
            ));
            let uses = cursor
                .scan_pictures(&valid, record, || false)
                .unwrap()
                .unwrap();
            let usage = uses.iter().find(|u| u.picture == picture.id).unwrap();
            let expected = i.checked_sub(1).map(|j| graph.pictures()[j].id);
            assert!(usage.references.iter().copied().eq(expected));
        }

        let bytes = local_ras::unresolved_predictions_ras(explicit);
        let invalid = open("prior.obu", bytes[local_ras::RAS_CUT..].to_vec());
        let graph = invalid.presentation();
        assert!(!graph.pictures().is_empty());
        for picture in graph.pictures() {
            let trigger = graph.action(picture.producer).unwrap().record;
            assert_eq!(invalid.nearest_restart_before(trigger), None);
        }
    }
}

#[test]
fn av2_ras_replays_a_local_bridge_tip_and_lower_layer_redisplay() {
    use local_ras::{LAYERED_CUT, RAS_CUT, local_bridge_ras, local_tip_ras, lower_redisplay_ras};
    for (bytes, hidden) in [(local_bridge_ras(), 2), (local_tip_ras(), 3)] {
        verify_ras_replay(&open("local.obu", bytes[RAS_CUT..].to_vec()), hidden);
    }
    // The lower display is triggered by the SEF but owned by its source.
    // The following RAS in the same TU never consumes that reference.
    for (bridge, hash) in [
        (
            false,
            "c2f335e5878f512ffc534a4e1458e4a764d98e57c67048a7b5f95a6dca8baf1a",
        ),
        (
            true,
            "2204d50375f7808280c54af6249b5e46ae9f084a3895f928fe67773685e7096f",
        ),
    ] {
        let bytes = lower_redisplay_ras(bridge);
        let s = open("lower.obu", bytes[LAYERED_CUT..].to_vec());
        verify_ras_outputs(
            &s,
            usize::from(bridge),
            [
                if bridge {
                    RasScan::Bridge
                } else {
                    RasScan::Coded(None)
                },
                RasScan::Coded(None),
            ],
            hash,
        );
        let graph = s.presentation();
        let display = &graph.displays()[0];
        assert_ne!(
            display.trigger,
            graph.pictures()[usize::from(bridge)].producer
        );
    }
}

#[test]
fn av2_ras_preserves_the_output_from_the_lower_layer() {
    for implicit in [false, true] {
        let bytes = local_ras::lower_output_ras(implicit);
        let s = open("lower.obu", bytes[local_ras::LAYERED_CUT..].to_vec());
        verify_ras_outputs(
            &s,
            0,
            [RasScan::Coded(None), RasScan::Coded(None)],
            "c2f335e5878f512ffc534a4e1458e4a764d98e57c67048a7b5f95a6dca8baf1a",
        );
    }
}

fn ivf64(records: &[&[u8]]) -> Bytes {
    let mut ivf = ivf_records(records);
    ivf[12..16].copy_from_slice(&[64, 0, 64, 0]);
    ivf.into()
}

fn ivf_records(records: &[&[u8]]) -> Vec<u8> {
    let mut ivf = IVF[..32].to_vec();
    ivf[24..28].copy_from_slice(&(records.len() as u32).to_le_bytes());
    for (i, record) in records.iter().enumerate() {
        ivf.extend_from_slice(&(record.len() as u32).to_le_bytes());
        ivf.extend_from_slice(&(i as u64).to_le_bytes());
        ivf.extend_from_slice(record);
    }
    ivf
}

#[test]
fn av2_ras_replays_the_hidden_intra_in_the_same_temporal_unit() {
    // The hidden intra refreshes slot 1. The displayed RAS replaces it
    // and supplies the reference for the next TU. Neither is a closed key.
    let bytes = local_ras::hidden_intra_ras(local_ras::RAS_START);
    let raw = bytes[local_ras::RAS_CUT..].to_vec();
    let (first, tail) = raw.split_at(raw.len() - local_ras::RAS_START[164..].len());
    verify_ras_replay(&open("hidden.obu", raw.clone()), 1);
    for records in [vec![raw.as_slice()], vec![first, tail]] {
        verify_ras_replay(&open("hidden.ivf", ivf64(&records)), 1);
    }
}

#[test]
fn av2_ras_entry_replays_without_turning_a_switch_into_a_closed_key() {
    use analyzer_inputs::{ByteSource, InputOptions, formats};
    let bare = &include_bytes!("../../../codec/av2/tests/data/avm-ras-start.obu")[115..];
    let raw = Bytes::from_static(bare);
    verify_ras_replay(&open("switch.obu", raw.clone()), 0);
    assert!(
        InputOptions::default()
            .with_av2_complete_stream()
            .open_source(ByteSource::from_bytes("switch.obu", raw), formats::AV2_OBU)
            .is_err()
    );
    let retained = &include_bytes!("../../../codec/av2/tests/data/avm-ras-retained.obu")[115..];
    let incomplete = open("missing.obu", Bytes::from_static(retained));
    let view = incomplete.presentation();
    for picture in view.pictures() {
        let record = view.action(picture.producer).unwrap().record;
        assert_eq!(incomplete.nearest_restart_before(record), None);
    }
}

#[test]
fn av2_an_open_start_is_a_replay_candidate_without_becoming_a_closed_key() {
    use analyzer_inputs::{ByteSource, InputOptions, formats};
    let data = &include_bytes!("../../../codec/av2/tests/data/avm-fwd.obu")[300..];
    let mut ivf = IVF[..32].to_vec();
    ivf[12..16].copy_from_slice(&[64, 0, 64, 0]);
    ivf[24..28].copy_from_slice(&1u32.to_le_bytes());
    ivf.extend_from_slice(&(data.len() as u32).to_le_bytes());
    ivf.extend_from_slice(&7u64.to_le_bytes());
    ivf.extend_from_slice(data);
    for (name, raw, format) in [
        ("cold.obu", Bytes::from_static(data), formats::AV2_OBU),
        ("cold.ivf", Bytes::from(ivf), formats::IVF),
    ] {
        let s = open(name, raw.clone());
        let graph = s.presentation();
        assert_eq!(graph.pictures().len(), 4, "{name}");
        assert_eq!(graph.displays().len(), 4);
        let first = graph.action(graph.pictures()[0].producer).unwrap().record;
        let mut scanner = playback().video();
        for picture in graph.pictures().iter().rev() {
            let record = graph.action(picture.producer).unwrap().record;
            let uses = scanner
                .scan_pictures(&s, record, || false)
                .unwrap()
                .unwrap();
            assert!(uses.iter().any(|usage| usage.picture == picture.id));
            for used in uses {
                let id = |i: usize| graph.pictures()[i].id;
                if used.picture == id(3) {
                    // The final TIP synthesizes P18 between P17 and P19.
                    assert_eq!(used.references, [id(2), id(1)]);
                } else {
                    assert!(
                        used.references
                            .iter()
                            .all(|id| graph.picture(*id).is_some())
                    );
                }
            }
        }
        let mut cursor = playback().video();
        let mut hash = Sha256::new();
        for event in graph.displays() {
            let trigger = graph.action(event.trigger).unwrap().record;
            assert_eq!(s.nearest_keyframe_before(trigger), None);
            assert_eq!(s.nearest_restart_before(trigger), Some(first));
            let selection = VideoSelection::Display(event.id);
            let hot = ready(cursor.decode_selection(&s, trigger, selection, || false));
            let cold = ready(
                playback()
                    .video()
                    .decode_selection(&s, trigger, selection, || false),
            );
            assert_eq!(hot.planes.as_u8(), cold.planes.as_u8());
            for plane in hot.planes.as_u8().unwrap() {
                hash.update(plane);
            }
        }
        assert_eq!(
            format!("{:x}", hash.finalize()),
            "cc7a266a812a4f02c5df8008680d5e23d72f374ffd9a4efdef76b46f5437adb6"
        );
        assert!(
            InputOptions::default()
                .with_av2_complete_stream()
                .open_source(ByteSource::from_bytes(name, raw), format)
                .is_err()
        );
    }
}

#[test]
fn av2_operating_point_replays_omitted_temporal_units_and_keeps_the_original_source() {
    use analyzer_inputs::{ByteSource, InputOptions, formats};
    let tip = include_bytes!("../../../codec/av2/tests/data/avm-mlayer-tip.obu");
    let t3 = include_bytes!("../../../codec/av2/tests/data/avm-leading-t3.obu");
    // Local OPS 1 has three operating points. Only the middle one retains T1..T3.
    // Both the full stream and the open entry (OLK) start with a temporal delimiter.
    let points = &[
        0x0e, 0x48, 0x0b, 0, 0, 2, 0, 0x44, 2, 0, 0x7c, 2, 0, 0x44, 0x40,
    ];
    let insert =
        |at: usize| Bytes::from([&t3[at..at + 2], points.as_slice(), &t3[at + 2..]].concat());
    // AVM 1.0.0 --select-local-ops=X,OPS,INDEX --all-layers --rawvideo.
    for (input, op, complete, count, sha) in [
        (
            Bytes::from_static(tip),
            "0:0:0",
            true,
            3,
            "b0840e080d857f89a74c6edbc51b5d8052d38283db9a71bf68640ebe29e6d212",
        ),
        (
            insert(0),
            "0:1:0",
            true,
            2,
            "b11d50f8c95ddee4466cf06f012480fb1f2702b9673c584a79f5fc9a4552a0a5",
        ),
        (
            insert(0),
            "0:1:1",
            true,
            12,
            "25fc3177d9387f6317926611e3097c17d4d81846ecc5599df58733e542babfcb",
        ),
        (
            insert(77),
            "0:1:1",
            false,
            4,
            "fd01774b798dbc4cdd19b4d11521e3a70a292621caa965021701440c5f4214aa",
        ),
    ] {
        let mut options = InputOptions::default()
            .with_av2_operating_point(InputOptions::parse_av2_operating_point(op).unwrap());
        if complete {
            options = options.with_av2_complete_stream();
        }
        let session = options
            .open_source(ByteSource::from_bytes("ops", input), formats::AV2_OBU)
            .unwrap();
        verify_av2_point(&session, count, sha);
    }
}

fn verify_av2_point(session: &AnalysisSession, count: usize, sha: &str) {
    let graph = session.presentation();
    assert_eq!(graph.displays().len(), count);
    let mut cursor = playback().video();
    let mut hash = Sha256::new();
    for event in graph.displays() {
        let trigger = graph.action(event.trigger).unwrap().record;
        let selection = VideoSelection::Display(event.id);
        let hot = ready(cursor.decode_selection(session, trigger, selection, || false));
        let cold = ready(
            playback()
                .video()
                .decode_selection(session, trigger, selection, || false),
        );
        assert_eq!(hot.planes.as_u8(), cold.planes.as_u8());
        for plane in hot.planes.as_u8().unwrap() {
            hash.update(plane);
        }
    }
    assert_eq!(format!("{:x}", hash.finalize()), sha);
}

#[test]
fn complete_av2_replays_the_last_displays_in_avm_order() {
    // AVM 1.0.0 --rawvideo (retain native monochrome), including the drain. The resize
    // stream's last instruction releases two pictures before end of input.
    for (name, count, expected) in [
        (
            "avm-order-resize.obu",
            4,
            "147f97910cdb69dc349e72482fcb85d8bcfc11ccb0d2199882453885aacf57d9",
        ),
        (
            "avm-order-projection.obu",
            8,
            "06989f7683adcf4d8e03cefc42ed79cca4ed1a88f0e67cf54164db4d60e4cf5b",
        ),
        (
            "avm-leading-m1.obu",
            12,
            "7f35b1b216a97aa77becf94d1359bfa952e1aa5b9d295494b0c492e5e5cec14b",
        ),
    ] {
        let session = analyzer_inputs::InputOptions::default()
            .with_av2_complete_stream()
            .open_file(Path::new("../../codec/av2/tests/data").join(name))
            .unwrap();
        let graph = session.presentation();
        assert_eq!(graph.displays().len(), count);
        let mut cursor = playback().video();
        let mut hash = Sha256::new();
        for event in graph.displays() {
            let record = graph.action(event.trigger).unwrap().record;
            let selection = VideoSelection::Display(event.id);
            let hot = ready(cursor.decode_selection(&session, record, selection, || false));
            let cold = ready(playback().video().decode_selection(
                &session,
                record,
                selection,
                || false,
            ));
            assert_eq!(hot.planes.as_u8(), cold.planes.as_u8());
            for plane in hot.planes.as_u8().unwrap() {
                hash.update(plane);
            }
        }
        assert_eq!(format!("{:x}", hash.finalize()), expected, "{name}");
    }

    // A single implicit display on its producer's record still needs an
    // explicit occurrence when opening the same bytes as a whole stream.
    let session = analyzer_inputs::InputOptions::default()
        .with_av2_complete_stream()
        .open_source(
            analyzer_inputs::ByteSource::from_bytes(
                "sole.av2",
                [&IVF[44..286], &IVF[298..530]].concat().into(),
            ),
            analyzer_inputs::formats::AV2_OBU,
        )
        .unwrap();
    verify(
        &session,
        2,
        8,
        "b601bb8d8540f2fbd80285319b924dedcdc394f58a141b6f6a9cccda3e3f59da",
    );
}

#[test]
fn av2_ivf_and_obu_select_two_distinct_displays_from_one_record() {
    for session in [
        open("video.ivf", IVF),
        open("video.obu", [&IVF[44..286], &IVF[298..]].concat()),
    ] {
        let graph = session.presentation();
        let last = graph.action(graph.displays()[2].trigger).unwrap().record;
        assert_eq!(graph.displays_for_record(last).count(), 2);
        verify(&session, 3, 8, AV2_HASH);
    }
}

#[test]
fn hidden_key_and_overlay_in_the_same_temporal_unit_replay_in_both_framings() {
    let ivf = include_bytes!("../../../codec/av2/tests/data/avm-overlay.ivf");
    let raw = [
        (44, 343),
        (355, 604),
        (616, 631),
        (643, 689),
        (701, 765),
        (777, 806),
        (818, 860),
        (872, 905),
    ]
    .into_iter()
    .flat_map(|(start, end)| ivf[start..end].iter().copied())
    .collect::<Vec<_>>();
    for session in [open("overlay.ivf", &ivf[..]), open("overlay.obu", raw)] {
        let graph = session.presentation();
        assert_eq!(graph.pictures().len(), 13);
        assert!(
            graph
                .first_display_for_picture(graph.pictures()[0].id)
                .is_none()
        );
        assert_eq!(graph.displays()[0].target, Ok(graph.pictures()[1].id));
        verify(
            &session,
            12,
            8,
            "056c227d3ed206aee6650bb809bfbe5600db822d62e24e34247b9411a54226d0",
        );
    }
}

#[test]
fn an_ivf_record_can_contain_a_delimiter_and_the_previous_units_padding() {
    for middle in [&IVF[298..300], &[1, 0x64, 1, 8]] {
        let mut bytes = IVF[..32].to_vec();
        bytes[24..28].copy_from_slice(&3u32.to_le_bytes());
        for (time, payload) in [(0u64, &IVF[44..286]), (1, middle), (2, &IVF[300..])] {
            bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&time.to_le_bytes());
            bytes.extend_from_slice(payload);
        }
        let s = open("split.ivf", bytes);
        assert_eq!(s.frames.len(), 3);
        assert_eq!(s.presentation().pictures().len(), 3);
        verify(&s, 3, 8, AV2_HASH);
    }
}
#[path = "../../../codec/av2/tests/support/open_multistream.rs"]
mod open_multistream;

#[test]
fn av2_cold_open_preserves_each_streams_history_when_the_other_discards_leading_pictures() {
    // Compute each digest from AVM v1.0.0 raw output in trigger order. In the
    // late-join case the first stream keeps its two pending inter pictures.
    for (name, raw, count, expected, digest) in [
        (
            "mixed.obu",
            open_multistream::mixed(),
            7,
            &[3, 1, 5, 6, 4][..],
            "6985c95ae1c94ec85d0773dee1f5e50f8569b3822461bf5e0e33b92dab8e528c",
        ),
        (
            "swapped.obu",
            open_multistream::swapped(),
            9,
            &[3, 5, 1, 7, 8, 6],
            "319ad4354163740e0b8804bd71737a5c40526374af330a8603113ac07ffaeb64",
        ),
        (
            "join.obu",
            open_multistream::join_inter(),
            8,
            &[0, 2, 4, 5, 3, 7, 6],
            "ad4cc51a741d8649f9039a2b9986f3bcc0d78b4ac0c8e258078f7aa334ad6519",
        ),
    ] {
        use analyzer_inputs::{AnalyzerError, ByteSource, InputOptions, formats};
        let raw = Bytes::from(raw);
        let s = open(name, raw.clone());
        // A late OLK remains a cut even when the first stream started at a CLK.
        assert!(
            matches!(
                InputOptions::default()
                    .with_av2_complete_stream()
                    .open_source(ByteSource::from_bytes(name, raw), formats::AV2_OBU),
                Err(AnalyzerError::InvalidRange(_))
            ),
            "{name}"
        );
        let graph = s.presentation();
        let first = graph.action(graph.pictures()[0].producer).unwrap().record;
        let mut cursor = playback().video();
        let mut hash = Sha256::new();
        let mut displayed = Vec::new();
        for event in graph.displays() {
            let trigger = graph.action(event.trigger).unwrap().record;
            assert_eq!(s.nearest_restart_before(trigger), Some(first), "{name}");
            let selected = VideoSelection::Display(event.id);
            let hot = ready(cursor.decode_selection(&s, trigger, selected, || false));
            let cold = ready(
                playback()
                    .video()
                    .decode_selection(&s, trigger, selected, || false),
            );
            assert_eq!(hot.layout(), cold.layout());
            assert_eq!((hot.width(), hot.height()), (cold.width(), cold.height()));
            assert_eq!(hot.source_bit_depth(), 8);
            assert_eq!(hot.planes.as_u8(), cold.planes.as_u8());
            displayed.push(event.target.unwrap().0);
            for plane in hot.planes.as_u8().unwrap() {
                hash.update(plane);
            }
        }
        assert_eq!(displayed, expected, "{name}");
        assert_eq!(format!("{:x}", hash.finalize()), digest, "{name}");
        let mut scanner = playback().video();
        for picture in graph.pictures().iter().rev() {
            let record = graph.action(picture.producer).unwrap().record;
            let uses = scanner
                .scan_pictures(&s, record, || false)
                .unwrap()
                .unwrap();
            assert!(uses.iter().any(|usage| usage.picture == picture.id));
        }
        assert_eq!(graph.pictures().len(), count);
    }
}

#[test]
fn av2_partial_start_skips_only_the_waiting_layer_and_keeps_the_recording_clock() {
    use analyzer_inputs::{ByteSource, InputOptions, formats};

    let x = include_bytes!("../../../codec/av2/tests/data/avm-x-restart.obu");
    // A P for X1 before the first available key and again between pictures.
    // The next unit has a usable X0 picture and another X1 P in the same TU.
    let waiting = [&x[..11], &x[525..544]].concat();
    let groups = [
        &waiting[..],
        &x[544..795],
        &x[523..544],
        &x[795..1045],
        &x[1045..],
    ];
    let mut ivf = IVF[..32].to_vec();
    ivf[24..28].copy_from_slice(&(groups.len() as u32).to_le_bytes());
    for (i, group) in groups.iter().enumerate() {
        ivf.extend_from_slice(&(group.len() as u32).to_le_bytes());
        ivf.extend_from_slice(&(i as u64).to_le_bytes());
        ivf.extend_from_slice(group);
    }
    for (name, bytes, format) in [
        ("seek.obu", Bytes::from(groups.concat()), formats::AV2_OBU),
        ("seek.ivf", Bytes::from(ivf), formats::IVF),
    ] {
        let s = open(name, bytes.clone());
        let graph = s.presentation();
        assert_eq!(s.format, format);
        assert_eq!(graph.pictures().len(), 3, "{name} {:?}", s.diagnostics);
        let explicit = InputOptions::default()
            .open_source(ByteSource::from_bytes(name, bytes.clone()), format)
            .unwrap();
        assert_eq!(explicit.presentation().displays(), graph.displays());
        assert_eq!(graph.displays().len(), 3);
        let first = graph.action(graph.pictures()[0].producer).unwrap().record;
        let mut cursor = playback().video();
        let mut hash = Sha256::new();
        // Presentation order differs from IVF sample order. Both the
        // implicit release and the immediately shown picture keep their producer.
        for (event, tick) in graph.displays().iter().zip([1, 4, 3]) {
            let target = graph.picture(event.target.unwrap()).unwrap();
            assert_eq!(target.layer.unwrap().extended, Some(0));
            let id = graph.action(target.producer).unwrap().record;
            assert_eq!(s.nearest_restart_before(id), Some(first));
            assert_eq!(s.nearest_keyframe_before(id), None);
            if format == formats::IVF {
                assert_eq!(id.0, tick);
                assert_eq!(s.display_clock_record(event.id), Some(id));
                // IVF timestamps belong to records, which can have multiple displays.
                assert_eq!(s.frame_time(id).unwrap().ticks, u64::from(tick));
                assert_eq!(s.display_time(event.id), None);
            }
            let selection = VideoSelection::Picture(target.id);
            let hot = ready(cursor.decode_selection(&s, id, selection, || false));
            let cold = ready(
                playback()
                    .video()
                    .decode_selection(&s, id, selection, || false),
            );
            assert_eq!(hot.planes.as_u8(), cold.planes.as_u8());
            digest(&mut hash, &hot, 8);
        }
        // AVM output for the independently extracted X0 stream.
        assert_eq!(format!("{:x}", hash.finalize()), AV2_HASH);
        assert!(
            InputOptions::default()
                .with_av2_complete_stream()
                .open_source(ByteSource::from_bytes(name, bytes), format)
                .is_err()
        );
    }
}

#[test]
fn an_ivf_record_can_restart_after_waiting_for_a_different_extended_layer() {
    let x = include_bytes!("../../../codec/av2/tests/data/avm-x-restart.obu");
    // X1 has no history at the cut. A later TU in the same IVF record
    // refreshes both layers and can be replayed from the record boundary.
    let record = [&x[..11], &x[525..544], &x[..291]].concat();
    let mut bytes = IVF[..32].to_vec();
    bytes[24..28].copy_from_slice(&1u32.to_le_bytes());
    bytes.extend_from_slice(&(record.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&3u64.to_le_bytes());
    bytes.extend_from_slice(&record);
    let s = open("joined.ivf", bytes);
    let graph = s.presentation();
    assert_eq!(graph.pictures().len(), 2, "{:?}", s.diagnostics);
    let first = s.frames[0].id;
    assert_eq!(s.nearest_keyframe_before(first), None);
    assert_eq!(s.nearest_restart_before(first), Some(first));
    for picture in graph.pictures().iter().rev() {
        ready(playback().video().decode_selection(
            &s,
            first,
            VideoSelection::Picture(picture.id),
            || false,
        ));
    }
}

#[test]
fn av2_partial_start_does_not_redisplay_a_missing_sibling_slot() {
    let x = include_bytes!("../../../codec/av2/tests/data/avm-x-sef.obu");
    let s = open("sef.obu", &x[110..]);
    let graph = s.presentation();
    assert_eq!(graph.pictures().len(), 2);
    assert_eq!(graph.displays().len(), 2);
    for (event, y) in graph.displays().iter().zip([62, 63]).rev() {
        assert!(!graph.is_explicit_redisplay(event.id));
        let id = graph.action(event.trigger).unwrap().record;
        let cold = ready(playback().video().decode_thumbnail(&s, id, || false));
        assert!(cold.planes.as_u8().unwrap()[0].iter().all(|&v| v == y));
    }
}

// Separate §7.6 decoder contexts, with no MSDO and a single X in each TU.
// AVM 1.0.0 --rawvideo on each extracted K/P pair gives solid Y=16 or Y=191.
fn independent_av2_units() -> [Vec<u8>; 4] {
    let raw = include_bytes!("../../../codec/av2/tests/data/avm-x-closed.obu");
    [11..49, 49..89, 91..101, 101..112].map(|r| [&raw[..2], &raw[r]].concat())
}

fn check_independent_av2(s: &AnalysisSession, levels: [u8; 4]) {
    let graph = s.presentation();
    let pictures = graph.pictures();
    assert_eq!(pictures.len(), levels.len());
    let mut warm = playback().video();
    let mut scan = playback().video();
    for (i, y) in levels.into_iter().enumerate() {
        let picture = &pictures[i];
        let record = graph.action(picture.producer).unwrap().record;
        let display = graph.reconstruction_display(picture.id).unwrap();
        for video in [&mut warm, &mut playback().video()] {
            let selected = VideoSelection::Display(display.id);
            let frame = ready(video.decode_selection(s, record, selected, || false));
            assert!(frame.planes.as_u8().unwrap()[0].iter().all(|&v| v == y));
        }
        let uses = scan.scan_pictures(s, record, || false).unwrap().unwrap();
        let usage = uses.iter().find(|u| u.picture == picture.id).unwrap();
        let expected = i.checked_sub(2).map(|j| pictures[j].id);
        assert!(usage.references.iter().copied().eq(expected));
    }
}

#[test]
fn av2_independent_x_interleaving_preserves_each_prediction_source() {
    let [a, b, p, q] = independent_av2_units();
    check_independent_av2(
        &open("ab.obu", [&a[..], &b, &p, &q].concat()),
        [16, 191, 16, 191],
    );
    check_independent_av2(
        &open("ba.obu", [&b[..], &a, &q, &p].concat()),
        [191, 16, 191, 16],
    );
}

#[test]
fn av2_independent_x_replay_keeps_local_point_updates_on_their_own_branch() {
    use analyzer_inputs::{ByteSource, InputOptions, VideoColor, formats, indexed_video_color};

    let [mut a, mut b, mut p, mut q] = independent_av2_units();
    // §§6.10.1, 6.10.6. Both streams declare OPS 1 for M0/T0. X0
    // replaces its colour and X1 resets its own sets before the deltas.
    a.splice(2..2, [9, 0x48, 9, 0, 4, 3, 0x30, 4, 0x40, 0x40]);
    b.splice(2..2, [10, 0xc8, 1, 9, 0, 4, 3, 0x20, 4, 0x40, 0x40]);
    p.splice(2..2, [9, 0x48, 9, 0, 4, 3, 0x20, 4, 0x40, 0x40]);
    q.splice(2..2, [4, 0xc8, 1, 0x80, 0x40]);
    let full = Some(VideoColor::new(1, 1, 1, true));
    let limited = Some(VideoColor::new(1, 1, 1, false));
    for s in [
        open("local.obu", [&a[..], &b, &p, &q].concat()),
        InputOptions::default()
            .with_av2_complete_stream()
            .open_source(
                ByteSource::from_bytes("local.ivf", ivf_records(&[&a, &b, &p, &q]).into()),
                formats::IVF,
            )
            .unwrap(),
    ] {
        check_independent_av2(&s, [16, 191, 16, 191]);
        let graph = s.presentation();
        for (picture, color) in graph.pictures().iter().zip([full, limited, limited, None]) {
            let record = graph.action(picture.producer).unwrap().record;
            assert_eq!(indexed_video_color(&s, record), color);
        }
    }
}

#[test]
fn av2_global_point_updates_keep_complete_replay_history() {
    use analyzer_inputs::ingest::elementary::assemblies;

    let [mut a, _, p, _] = independent_av2_units();
    // §§7.3.6–7. A local reset follows a global reset in the same TU.
    let resets = [4, 0xc8, 31, 0x80, 0x40, 3, 0x48, 0x80, 0x40];
    a.splice(2..2, resets);
    let s = open("global.obu", [a, p].concat());
    let frames = assemblies(&s).unwrap().frames();
    assert_eq!(frames.len(), 2);
    assert!(frames.iter().all(|f| f.av2_branch().is_none()));

    // The same updates after an MSDO must not bypass the X0 to X2 reassignment.
    let mut data = include_bytes!("../../../codec/av2/tests/data/avm-x-renumber.obu").to_vec();
    data.splice(11..11, resets);
    check_extended_streams(data);
}

#[test]
fn av2_global_points_update_the_index_across_independent_replay_branches() {
    use analyzer_inputs::{VideoColor, indexed_video_color};

    // §6.10.1. X1 replaces the same global OPS 1, then cancels it.
    let [mut a, mut b, p, mut q] = independent_av2_units();
    a.splice(2..2, [12, 0xc8, 31, 9, 0, 4, 5, 0x30, 0, 0, 0, 0x18, 0x40]);
    b.splice(2..2, [12, 0xc8, 31, 9, 0, 4, 5, 0x20, 0, 0, 0, 0x18, 0x40]);
    q.splice(2..2, [4, 0xc8, 31, 8, 0x40]);
    let s = open("global.obu", [&a[..], &b, &p, &q].concat());
    check_independent_av2(&s, [16, 191, 16, 191]);
    let graph = s.presentation();
    for (pic, full) in graph
        .pictures()
        .iter()
        .zip([Some(true), Some(false), Some(false), None])
    {
        let record = graph.action(pic.producer).unwrap().record;
        let expected = full.map(|v| VideoColor::new(1, 1, 1, v));
        assert_eq!(indexed_video_color(&s, record), expected);
        let selection = VideoSelection::Picture(pic.id);
        let image = ready(
            playback()
                .video()
                .decode_selection(&s, record, selection, || false),
        );
        assert_eq!(image.color.coded(), expected.unwrap_or_default());
    }
    check_independent_av2(
        &open("mixed.ivf", ivf_records(&[&a, &[&b[..], &p].concat(), &q])),
        [16, 191, 16, 191],
    );
}

#[test]
fn av2_global_point_inheritance_needs_the_declaration_but_not_the_peers_tile() {
    use analyzer_inputs::{ByteSource, InputOptions, formats};

    let [a, mut b, mut p, mut q] = independent_av2_units();
    // Global OPS 3 inherits X0/M0/T0 from global OPS 2 in X1's earlier TU.
    let global = [13, 0xc8, 31, 0x11, 0, 1, 6, 0, 0, 0, 0, 0x80, 0x88, 0x40];
    p.splice(
        2..2,
        [13, 0xc8, 31, 0x19, 0, 2, 6, 0, 0, 0, 0, 0x88, 0, 0x40],
    );
    let complete = |data: Vec<u8>| {
        InputOptions::default()
            .with_av2_complete_stream()
            .open_source(ByteSource::from_bytes("ops", data.into()), formats::AV2_OBU)
    };
    assert!(complete([&a[..], &p].concat()).is_err());
    q.splice(2..2, global);
    // X1's delta holds the declaration but its key predates X0's own restart.
    check_independent_av2(
        &complete([&b[..], &a, &q, &p].concat()).unwrap(),
        [191, 16, 191, 16],
    );

    b[27] -= 1;
    b.pop();
    b.splice(2..2, global);
    let s = complete([&a[..], &b, &p].concat()).unwrap();
    let graph = s.presentation();
    let pictures = graph.pictures();
    let action = |i: usize| graph.action(pictures[i].producer).unwrap();
    let mut cursor = playback().video();
    let DecodeState::Undecodable { missing_prereq, .. } = cursor.decode_selection(
        &s,
        action(1).record,
        VideoSelection::Picture(pictures[1].id),
        || false,
    ) else {
        panic!("truncated X1 tile unexpectedly decoded")
    };
    assert_eq!(missing_prereq.frame_id(), action(1).record);
    let image = ready(cursor.decode_selection(
        &s,
        action(2).record,
        VideoSelection::Picture(pictures[2].id),
        || false,
    ));
    assert_eq!(image.planes.as_u8().unwrap()[0][0], 16);
    let blocks = image.blocks.as_ref().unwrap().av2_blocks().unwrap();
    assert_eq!(blocks.at(0, 0).unwrap().unit_id, action(2).units[0]);
    let uses = cursor
        .scan_pictures(&s, action(2).record, || false)
        .unwrap()
        .unwrap();
    assert_eq!(uses[0].references, [pictures[0].id]);
}

#[test]
fn av2_global_point_resets_require_fresh_timing_bindings_before_pixel_replay() {
    use analyzer_inputs::{ByteSource, InputOptions, formats};
    let [mut a, mut b, mut p, q] = independent_av2_units();
    // §6.11. The X31 reset cancels X0's OPS 1, so an M0 BRT using
    // that same number needs an actual intervening declaration.
    let set = [8, 0x48, 9, 0, 0, 2, 0, 0x44, 0x40];
    a.splice(2..2, set);
    b.splice(2..2, [4, 0xc8, 31, 0x80, 0x40]);
    p.splice(2..2, [3, 0x3c, 0x89, 0x82]);
    let complete = |p: &[u8]| {
        InputOptions::default()
            .with_av2_complete_stream()
            .open_source(
                ByteSource::from_bytes("brt", [&a[..], &b, p, &q].concat().into()),
                formats::AV2_OBU,
            )
    };
    assert!(complete(&p).is_err());
    p.splice(2..2, set);
    check_independent_av2(&complete(&p).unwrap(), [16, 191, 16, 191]);
}

#[test]
fn av2_local_lcr_replay_follows_its_own_x_and_sequence() {
    use analyzer_inputs::{VideoColor, indexed_video_color};

    let [mut a, mut b, p, q] = independent_av2_units();
    // §§6.4.1, 6.8.3. Both SHs select local LCR 1 without a parent.
    // X0 signals BT.709 full, X1 studio. A new X0 CLK selects LCR 2.
    let mut next = a.clone();
    a[6] |= 0x08;
    b[7] |= 0x08;
    next[6] |= 0x10;
    a.splice(2..2, [5, 0x40, 4, 0, 0x23, 0x40]);
    b.splice(2..2, [6, 0xc0, 1, 4, 0, 0x22, 0x40]);
    next.splice(2..2, [5, 0x40, 8, 0, 0x22, 0x40]);
    check_independent_av2(
        &open("local.obu", [&a[..], &b, &p, &q].concat()),
        [16, 191, 16, 191],
    );

    let s = open("replace.obu", [&a[..], &b, &p, &next, &q, &p].concat());
    let graph = s.presentation();
    assert_eq!(graph.pictures().len(), 6);
    let mut warm = playback().video();
    // AVM 1.0.0 on X0 K P K P and X1 K P. Jump back across X0's
    // declaration change as well as forward through X1's older history.
    for (i, y, full) in [
        (0, 16, true),
        (3, 16, false),
        (5, 16, false),
        (1, 191, false),
        (4, 191, false),
        (2, 16, true),
    ] {
        let picture = &graph.pictures()[i];
        let record = graph.action(picture.producer).unwrap().record;
        assert_eq!(
            indexed_video_color(&s, record),
            Some(VideoColor::new(1, 1, 1, full))
        );
        for video in [&mut warm, &mut playback().video()] {
            let selected = VideoSelection::Picture(picture.id);
            let frame = ready(video.decode_selection(&s, record, selected, || false));
            assert!(frame.planes.as_u8().unwrap()[0].iter().all(|&v| v == y));
        }
    }
}

#[test]
fn av2_parent_lcr_and_msdo_still_require_physical_replay() {
    use analyzer_inputs::ingest::elementary::{FrameSyntax, assemblies};

    let [mut a, _, p, _] = independent_av2_units();
    // Local 1 references global 1 (§7.3.8.3), even with just X0 present.
    a[6] |= 0x08;
    a.splice(
        2..2,
        [
            10, 0xc0, 31, 0x20, 0, 0, 0, 0x40, 0, 0, 0x40, 5, 0x40, 0x24, 0, 0, 0x40,
        ],
    );
    let s = open("parent.obu", [a, p].concat());
    let frames = assemblies(&s).unwrap().frames();
    assert_eq!(frames.len(), 2);
    assert!(frames.iter().all(|f| f.av2_branch().is_none()));

    // X0 moves to X2 at a CLK. Reuse local ID 1 with a new colour on X2.
    // The MSDO still controls the new key and the delayed output from X0.
    let mut data = include_bytes!("../../../codec/av2/tests/data/avm-x-renumber.obu").to_vec();
    data[15] = 0x20;
    data[560] = 0x20;
    data.splice(555..555, [6, 0xc0, 2, 4, 0, 0x22, 0x40]);
    data.splice(11..11, [5, 0x40, 4, 0, 0x23, 0x40]);
    let moved = check_extended_streams(data);
    for frame in assemblies(&moved).unwrap().frames() {
        assert!(frame.av2_branch().is_none());
        let FrameSyntax::Av2 { header, color, .. } = frame.syntax else {
            panic!("AV2")
        };
        let expected = match header.xlayer_id() {
            0 => Some(true),
            1 => None,
            2 => Some(false),
            _ => panic!("unexpected extended layer"),
        };
        assert_eq!(color.map(|c| c.full_range), expected);
    }
}

#[test]
fn av2_independent_x_replay_does_not_treat_an_ivf_tick_as_a_single_layer() {
    let [a, b, p, q] = independent_av2_units();
    // A record can start with X1's key before an X0 delta. Two unrelated
    // restarts can also share the same record and therefore the same clock.
    for records in [
        ivf_records(&[&a, &[&b[..], &p].concat(), &q]),
        ivf_records(&[&[&a[..], &b].concat(), &[&p[..], &q].concat()]),
        ivf_records(&[&[&a[..], &b, &p, &q].concat()]),
    ] {
        check_independent_av2(&open("mixed.ivf", records), [16, 191, 16, 191]);
    }
}

#[test]
fn av2_independent_x_tile_failure_belongs_only_to_its_own_stream() {
    use analyzer_decode::VideoDecoder;

    let [a, mut bad, p, _] = independent_av2_units();
    // Keep the complete X1 header but remove the final byte of tile data.
    assert_eq!(bad[27], 14);
    bad[27] -= 1;
    bad.pop();
    for (data, peer) in [
        ([&bad[..], &a, &p].concat(), 0),
        ([&a[..], &bad, &p].concat(), 1),
    ] {
        let s = open("bad-peer.obu", data);
        let graph = s.presentation();
        let pictures = graph.pictures();
        let record = |i: usize| graph.action(pictures[i].producer).unwrap().record;
        let mut video = playback().video();
        let DecodeState::Undecodable { missing_prereq, .. } = video.decode_frame(&s, record(peer))
        else {
            panic!("truncated X1 tile unexpectedly decoded");
        };
        assert_eq!(missing_prereq.frame_id(), record(peer));
        let delta = ready(video.decode_frame(&s, record(2)));
        assert!(delta.planes.as_u8().unwrap()[0].iter().all(|&v| v == 16));
        let uses = video
            .scan_pictures(&s, record(2), || false)
            .unwrap()
            .unwrap();
        assert_eq!(uses[0].references, [pictures[1 - peer].id]);
    }
}

#[test]
fn av2_independent_x_scan_skips_a_damaged_prior_sequence_in_a_mixed_record() {
    let [a, b, p, q] = independent_av2_units();
    let mut bad = b.clone();
    bad[27] -= 1;
    bad.pop();
    // The mixed sample needs the first X0 key and a fresh X1 key.
    // A damaged X1 can even share the seek record with that X0 key.
    for file in [
        ivf_records(&[&a, &bad, &[&p[..], &b].concat(), &q]),
        ivf_records(&[&[&a[..], &bad].concat(), &[&p[..], &b].concat(), &q]),
    ] {
        let s = open("mixed.ivf", file);
        let graph = s.presentation();
        let pictures = graph.pictures();
        assert_eq!(pictures.len(), 5);
        let record = |i: usize| graph.action(pictures[i].producer).unwrap().record;
        let mut cursor = playback().video();
        for (i, y) in [(2, 16), (3, 191)] {
            let state = cursor.decode_selection(
                &s,
                record(i),
                VideoSelection::Picture(pictures[i].id),
                || false,
            );
            assert_eq!(ready(state).planes.as_u8().unwrap()[0][0], y);
        }
        for (i, previous) in [(2, 0), (4, 3), (2, 0)] {
            let uses = cursor
                .scan_pictures(&s, record(i), || false)
                .unwrap()
                .unwrap();
            assert_eq!(uses.len(), if i == 2 { 2 } else { 1 });
            assert_eq!(uses[0].references, [pictures[previous].id]);
        }
        assert!(
            cursor
                .scan_pictures(&s, record(1), || false)
                .unwrap()
                .is_err()
        );
    }
}

#[test]
fn av2_independent_x_scans_and_pictures_share_only_their_own_restart() {
    let [a, b, p, q] = independent_av2_units();
    let s = open("restart.obu", [&a[..], &b, &p, &a, &q, &p].concat());
    let graph = s.presentation();
    let pictures = graph.pictures();
    assert_eq!(pictures.len(), 6);
    let record = |i: usize| graph.action(pictures[i].producer).unwrap().record;
    let mut cursor = playback().video();
    // Continue X0 past X1, restart X0 and continue X1 past that
    // restart. The two identical X0 keys have distinct producers.
    for (i, next, y) in [(0, 2, 16), (3, 5, 16), (1, 4, 191)] {
        let state = cursor.decode_selection(
            &s,
            record(i),
            VideoSelection::Picture(pictures[i].id),
            || false,
        );
        assert_eq!(ready(state).planes.as_u8().unwrap()[0][0], y);
        let uses = cursor
            .scan_pictures(&s, record(next), || false)
            .unwrap()
            .unwrap();
        assert_eq!(uses[0].references, [pictures[i].id]);
        let uses = cursor
            .scan_pictures(&s, record(i), || false)
            .unwrap()
            .unwrap();
        assert!(uses[0].references.is_empty());
        let state = cursor.decode_selection(
            &s,
            record(next),
            VideoSelection::Picture(pictures[next].id),
            || false,
        );
        assert_eq!(ready(state).planes.as_u8().unwrap()[0][0], y);
    }
}

#[test]
fn av2_independent_x_cannot_restore_slots_across_a_broken_tu() {
    let [a, b, p, q] = independent_av2_units();
    // An empty TU breaks continuity. Repeating X0's SH makes the next
    // inter picture inspectable, but cannot supply its missing reference.
    let data = [&a[..], &a[..2], &a[..26], &p[2..], &b, &q, &a, &p].concat();
    let s = open("gap.obu", data);
    let graph = s.presentation();
    assert_eq!(graph.pictures().len(), 6);
    let mut cursor = playback().video();
    for (i, expected) in [Some(16), None, Some(191), Some(191), Some(16), Some(16)]
        .into_iter()
        .enumerate()
    {
        let picture = &graph.pictures()[i];
        let record = graph.action(picture.producer).unwrap().record;
        let state =
            cursor.decode_selection(&s, record, VideoSelection::Picture(picture.id), || false);
        if let Some(y) = expected {
            assert_eq!(ready(state).planes.as_u8().unwrap()[0][0], y);
        } else {
            assert!(state.frame().is_none());
        }
    }
}

#[test]
fn av2_independent_x_late_release_replays_the_original_colour_producer() {
    let [_, b, _, q] = independent_av2_units();
    let key = &IVF[44..286];
    let data = [key, &b, &IVF[298..530], &q, key].concat();
    let s = open("delayed.obu", data);
    let graph = s.presentation();
    let display = &graph.displays()[3];
    let trigger = graph.action(display.trigger).unwrap().record;
    let target = &graph.pictures()[2];
    assert_eq!(display.target, Ok(target.id));
    assert_ne!(trigger, graph.action(target.producer).unwrap().record);
    let selected = VideoSelection::Display(display.id);
    let frame = ready(
        playback()
            .video()
            .decode_selection(&s, trigger, selected, || false),
    );
    // AVM 1.0.0 --rawvideo, second output of the isolated X0 stream.
    assert_eq!(
        av2_digest(frame),
        "c05d7c771a1fbe79a097ac5e086f473213e6f1c83e62656231f2142280e3f28e"
    );
}

#[test]
fn av2_extended_layers_keep_separate_producers_through_local_restart_and_seek() {
    for data in [
        &include_bytes!("../../../codec/av2/tests/data/avm-x-restart.obu")[..],
        // Same streams, first stream changes from X0 to X2 at the
        // second CLK. It must first release its pending X0 picture.
        &include_bytes!("../../../codec/av2/tests/data/avm-x-renumber.obu")[..],
    ] {
        check_extended_streams(data);
    }
}

fn check_extended_streams(data: impl Into<Bytes>) -> AnalysisSession {
    let s = open("mixed.obu", data);
    let graph = s.presentation();
    assert_eq!(graph.pictures().len(), 8);
    assert_eq!(graph.displays().len(), 8);
    let mut cursor = playback().video();
    let mut color = Sha256::new();
    let mut mono = Vec::new();
    let first = graph.action(graph.pictures()[0].producer).unwrap().record;
    for event in graph.displays().iter() {
        let target = graph.picture(event.target.unwrap()).unwrap();
        let x = target.layer.unwrap().extended.unwrap();
        let record = graph.action(target.producer).unwrap().record;
        assert_eq!(s.nearest_restart_before(record), Some(first));
        let trigger = graph.action(event.trigger).unwrap().record;
        let frame =
            ready(
                cursor.decode_selection(&s, trigger, VideoSelection::Display(event.id), || false),
            );
        let mut cold = playback().video();
        let seek =
            ready(cold.decode_selection(&s, record, VideoSelection::Picture(target.id), || false));
        assert_eq!(frame.layout(), seek.layout());
        assert_eq!(frame.planes.as_u8(), seek.planes.as_u8());
        // The record thumbnail follows the last display it triggers, which
        // can be a different producer or even a different extended layer.
        if graph.displays_for_record(trigger).last().unwrap().id == event.id {
            assert!(cold.supports_thumbnail(&s, trigger));
            let thumbnail = ready(cold.decode_thumbnail(&s, trigger, || false));
            assert_eq!(thumbnail.planes.as_u8(), frame.planes.as_u8());
        }
        if graph.displays_for_record(record).next().is_none() {
            assert!(!cold.supports_thumbnail(&s, record));
        }
        match x {
            0 | 2 => digest(&mut color, &frame, 8),
            1 => {
                assert_eq!(frame.layout(), PlaneLayout::Monochrome);
                let y = &frame.planes.as_u8().unwrap()[0];
                assert!(y.iter().all(|&v| v == y[0]));
                mono.push(y[0]);
            }
            _ => panic!("unexpected extended layer"),
        }
    }
    assert_eq!(mono, [0, 85, 170]);
    assert_eq!(
        format!("{:x}", color.finalize()),
        "038487df30918cc2723a53ecdcad1b4462b8fb5c3238e90c752661b5965020e7"
    );
    s
}

#[test]
fn av2_extended_layers_follow_the_stream_through_swapped_x_ids() {
    for (bytes, levels) in [
        (
            &include_bytes!("../../../codec/av2/tests/data/avm-x-seek.obu")[..],
            [16, 191, 62, 16, 63, 16, 64],
        ),
        (
            &include_bytes!("../../../codec/av2/tests/data/avm-x-sef.obu")[..],
            [16, 191, 16, 191, 62, 191, 63],
        ),
    ] {
        let s = open("swapped.obu", bytes);
        let graph = s.presentation();
        assert_eq!(graph.displays().len(), levels.len());
        let first = graph.action(graph.pictures()[0].producer).unwrap().record;
        let mut cursor = playback().video();
        for (event, y) in graph.displays().iter().zip(levels) {
            let record = graph.action(event.trigger).unwrap().record;
            assert_eq!(s.nearest_restart_before(record), Some(first));
            let mut seek = playback().video();
            let selected = VideoSelection::Display(event.id);
            let live = ready(cursor.decode_selection(&s, record, selected, || false));
            let cold = ready(seek.decode_selection(&s, record, selected, || false));
            let thumb = ready(seek.decode_thumbnail(&s, record, || false));
            for picture in [live, cold, thumb] {
                assert_eq!(picture.layout(), PlaneLayout::Monochrome);
                assert!(picture.planes.as_u8().unwrap()[0].iter().all(|&v| v == y));
            }
            if graph.is_explicit_redisplay(event.id) {
                let producer = graph.picture(event.target.unwrap()).unwrap().producer;
                assert_eq!(graph.action(producer).unwrap().record.0, 8);
            }
        }
    }
}

#[test]
fn dropped_tu_breaks_both_checkpoint_and_cold_replay_until_a_key() {
    let input = [
        &IVF[44..286],
        &IVF[298..530],
        &IVF[44..46],
        &IVF[44..68],
        &IVF[532..],
        &IVF[44..286],
    ]
    .concat();
    let s = open("interrupted.obu", input);
    let graph = s.presentation();
    let pictures = graph.pictures();
    assert_eq!(pictures.len(), 4);
    let record = |i: usize| graph.action(pictures[i].producer).unwrap().record;
    let request = |i: usize| VideoSelection::Picture(pictures[i].id);
    for warm in [false, true] {
        let mut cursor = playback().video();
        if warm {
            for i in 0..2 {
                ready(cursor.decode_selection(&s, record(i), request(i), || false));
            }
        }
        assert!(
            cursor
                .decode_selection(&s, record(2), request(2), || false)
                .frame()
                .is_none()
        );
        ready(cursor.decode_selection(&s, record(3), request(3), || false));
        assert!(
            cursor
                .decode_selection(&s, record(2), request(2), || false)
                .frame()
                .is_none()
        );
    }
}

#[test]
fn av2_show_existing_and_pending_output_keep_their_own_clocks_in_either_order() {
    // Both explicit hints select slot 1. Hint 1 displays it before its
    // normal implicit output, hint 3 after it. AVM shows the same pixels twice.
    for (hint, explicit_index) in [(1, 1), (3, 2)] {
        let s = open("repeat.ivf", build_av2_repeat_ivf(hint));
        let graph = s.presentation();
        assert_eq!(graph.pictures().len(), 2);
        assert_eq!(graph.displays().len(), 3);
        let mut cursor = playback().video();
        for i in [1, 2] {
            let event = &graph.displays()[i];
            let trigger = graph.action(event.trigger).unwrap();
            assert_eq!(trigger.record, s.frames[2].id);
            assert_eq!(trigger.display == Some(event.id), i == explicit_index);
            assert_eq!(event.target, Ok(graph.pictures()[1].id));
            let clock = &s.frames[if i == explicit_index { 2 } else { 1 }];
            assert_eq!(s.display_clock_record(event.id), Some(clock.id));
            let frame = ready(cursor.decode_selection(
                &s,
                trigger.record,
                VideoSelection::Display(event.id),
                || false,
            ));
            assert_eq!(frame.pts_ms, clock.pts_ms);
            assert_eq!(frame.probe_pixel(0, 0).unwrap().luma_y, 72);
        }
    }
}

#[test]
fn show_existing_maps_a_second_display_to_the_original_pixels() {
    let bytes = [&IVF[44..286], &[1, 8, 3, 0x30, 0xc0, 0x0c]].concat();
    let s = open("show.obu", bytes);
    let graph = s.presentation();
    assert_eq!(graph.pictures().len(), 1);
    assert_eq!(graph.displays().len(), 2);
    let mut cursor = playback().video();
    for event in graph.displays().iter() {
        assert_eq!(event.target, Ok(graph.pictures()[0].id));
        let record = graph.action(event.trigger).unwrap().record;
        let frame =
            ready(cursor.decode_selection(&s, record, VideoSelection::Display(event.id), || false));
        assert_eq!(frame.probe_pixel(0, 0).unwrap().luma_y, 16);
    }
}

fn av2_digest(frame: DecodedVideoFrame) -> String {
    let mut hash = Sha256::new();
    digest(&mut hash, &frame, 8);
    format!("{:x}", hash.finalize())
}

#[test]
fn av2_redisplay_uses_its_own_grain_and_keeps_the_reconstruction_pristine() {
    // AVM 1.0.0, --i420 --rawvideo. These are two different real models for
    // the same tile. Neither repeat produces a new reference picture.
    const PLAIN: &str = "ef802620d335dc8c6489702ca64d08c7b3b95821a0633a36806ed0b59c30e835";
    const KEY: &str = "bcd9b0c2058f5956ed4e413cc6b83694bff7c03fc08bb16e41e5665fc46f5805";
    const REPEAT: &str = "8b44154bdb37b00957525bc0300cf97d8df30106f671ffb815dd79442f2b3891";
    // Digests over AVM's unmodified raw output, before and after grain.
    const RAW_MD5: u128 = 0xba9c5036d2e960e6abc1c58ac266cd83;
    const KEY_MD5: u128 = 0x5b5e3bed4dbc1c651ddcb8ce5005b2c0;
    const REPEAT_MD5: u128 = 0xfff733038b10bad564e55479359fdead;
    fn declare(data: &mut Vec<u8>, display: u128) {
        for (flags, digest) in [(0, RAW_MD5), (4, display)] {
            data.extend_from_slice(&[0x15, 0x20, 0xa2, 5, flags]);
            data.extend_from_slice(&digest.to_be_bytes());
            data.push(0x80);
        }
    }
    const SLOT5: &[u8] = &[
        0x0b, 0x5c, 0x20, 0xcb, 0xa0, 0x14, 0x7f, 0xd0, 1, 2, 1, 0x60,
    ];
    const SLOTS17: &[u8] = &[
        0x24, 0x5c, 0x82, 0x80, 0, 0, 0x0d, 0x56, 0x1a, 0x82, 0x7f, 0x93, 1, 0x2e, 0xa1, 0x0d,
        0xcd, 1, 0xf8, 0x39, 3, 0xf8, 1, 0x7b, 0, 0xff, 0x80, 2, 0x7f, 0xec, 0x6b, 0xbf, 0xf8,
        0x48, 0x54, 7, 0xe0,
    ];
    for (key, repeat) in [(true, true), (false, true), (true, false), (false, false)] {
        let mut data = IVF[44..68].to_vec();
        data[23] |= 4; // film_grain_params_present
        data.extend_from_slice(SLOT5);
        data.extend_from_slice(SLOTS17);
        if key {
            data.extend_from_slice(&[0xda, 1, 0x10, 0xe6, 0, 0x10, 0x88, 0, 0x1a, 0x24, 0x68]);
            data.extend_from_slice(&IVF[77..286]);
        } else {
            data.extend_from_slice(&IVF[68..286]);
        }
        declare(&mut data, if key { KEY_MD5 } else { RAW_MD5 });
        data.extend_from_slice(&[1, 8]);
        data.extend_from_slice(if repeat {
            &[6, 0x30, 0xc0, 0x0f, 0xab, 0x3c, 0x40]
        } else {
            &[3, 0x30, 0xc0, 0x0a]
        });
        declare(&mut data, if repeat { REPEAT_MD5 } else { RAW_MD5 });
        let s = open("grain.obu", data);
        let graph = s.presentation();
        assert_eq!(graph.pictures().len(), 1);
        assert_eq!(graph.displays().len(), 2);
        let picture = graph.pictures()[0].id;
        let mut cursor = playback().video();
        for i in [1, 0, 1] {
            let event = &graph.displays()[i];
            assert_eq!(event.target, Ok(picture));
            assert_eq!(graph.is_explicit_redisplay(event.id), i == 1);
            let action = graph.action(event.trigger).unwrap();
            let metadata = analyzer_inputs::ingest::elementary::assemblies(&s)
                .unwrap()
                .av2_metadata(action.units[0])
                .unwrap();
            assert_eq!(metadata.hashes.len(), 2);
            let expected = if i == 0 && key {
                KEY
            } else if i == 1 && repeat {
                REPEAT
            } else {
                PLAIN
            };
            let sources = s
                .configuration_spans(action.configuration.unwrap())
                .map(|s| s.range)
                .collect::<Vec<_>>();
            assert_eq!(sources.contains(&(24..36)), i == 0 && key);
            assert_eq!(sources.contains(&(36..73)), i == 1 && repeat);
            let selected = VideoSelection::Display(event.id);
            let frame = ready(cursor.decode_selection(&s, action.record, selected, || false));
            assert!(frame.picture_hash.as_ref().unwrap().is_verified());
            assert_eq!(av2_digest(frame), expected);
            let first = graph.action(graph.displays()[0].trigger).unwrap().record;
            let frame =
                ready(
                    cursor.decode_selection(&s, first, VideoSelection::Picture(picture), || false),
                );
            assert!(frame.picture_hash.as_ref().unwrap().is_verified());
            assert_eq!(av2_digest(frame), PLAIN);
        }
    }
}

#[test]
fn av2_cancelled_hash_is_inspectable_but_not_verified() {
    let mut data = IVF[44..286].to_vec();
    data.extend([0x15, 0x20, 0xa1, 5, 0]);
    data.extend([0xff; 16]);
    data.extend([0x80, 4, 0x20, 0xa8, 5, 0x80]);
    let s = open("cancel.av2", data);
    let graph = s.presentation();
    let event = &graph.displays()[0];
    let action = graph.action(event.trigger).unwrap();
    let md = analyzer_inputs::ingest::elementary::assemblies(&s)
        .unwrap()
        .av2_metadata(action.units[0])
        .unwrap();
    assert_eq!(md.updates.len(), 2);
    assert!(md.active.is_empty() && md.hashes.is_empty());
    let frame = ready(playback().video().decode_selection(
        &s,
        action.record,
        VideoSelection::Display(event.id),
        || false,
    ));
    assert_eq!(frame.picture_hash, None);
}

#[test]
fn av2_hash_failure_is_separate_from_preview_and_thumbnail_work() {
    use analyzer_playback::{PictureHashCheck, PictureHashMethod};
    let mut data = analyzer_inputs::demo::build_hashed_av2().to_vec();
    let end = data.len();
    data[end - 2] ^= 1;
    let s = open("mismatch.av2", data);
    let graph = s.presentation();
    let record = graph.action(graph.displays()[0].trigger).unwrap().record;
    let mut video = playback().video();
    let thumb = ready(video.decode_thumbnail(&s, record, || false));
    assert_eq!(thumb.picture_hash, None);
    let checked = ready(video.decode_selection(
        &s,
        record,
        VideoSelection::Display(graph.displays()[0].id),
        || false,
    ));
    assert_eq!(
        checked.picture_hash,
        Some(PictureHashCheck::Frame {
            method: PictureHashMethod::Md5,
            matches: false
        })
    );
    assert_eq!(thumb.planes, checked.planes);
}

#[test]
fn av2_custom_quantizers_are_bound_only_when_their_level_is_selected() {
    const CUSTOM: &[u8] = &[
        0x12, 0x58, 0x80, 5, 0xa8, 0x8c, 0x80, 0x45, 0x80, 0x43, 0x46, 0x20, 0x80, 0x29, 0x98,
        0x3f, 0xc1, 0x20, 0xe7,
    ];
    for (level14, matrix) in [
        (true, CUSTOM),
        (false, CUSTOM),
        (true, &[4, 0x58, 0x80, 1, 0xc0][..]),
        (true, &[4, 0x58, 0, 1, 0x80][..]),
    ] {
        let mut data = IVF[44..286].to_vec();
        if level14 {
            data[27..33].copy_from_slice(&[0xe6, 0, 0x10, 0x9e, 0xc0, 0]);
        }
        data.splice(24..24, matrix.iter().copied());
        let s = open("quantizer.obu", data);
        let graph = s.presentation();
        assert_eq!(graph.displays().len(), 1);
        let event = &graph.displays()[0];
        let action = graph.action(event.trigger).unwrap();
        let id = action.record;
        let mut cursor = playback().video();
        let state = cursor.decode_selection(&s, id, VideoSelection::Display(event.id), || false);
        // SHA-256 of AVM 1.0.0 --i420 --rawvideo --output-bit-depth=8.
        let expected = if matrix == CUSTOM && level14 {
            assert!(
                s.configuration_spans(action.configuration.unwrap())
                    .any(|span| span.range == (24..24 + matrix.len()))
            );
            "7f84697670b865e07323a67f32bbc207018156ba3162bbe8450b224491294079"
        } else if level14 {
            "073cacdc17fcf0659c2e49e139fd412ecb9722101808edb0b375816e4bd140f3"
        } else {
            "ef802620d335dc8c6489702ca64d08c7b3b95821a0633a36806ed0b59c30e835"
        };
        assert!(cursor.supports_thumbnail(&s, id));
        assert_eq!(av2_digest(ready(state)), expected);
        let thumbnail = ready(playback().video().decode_thumbnail(&s, id, || false));
        assert_eq!(av2_digest(thumbnail), expected);
    }
}

#[test]
fn color_interpretation_drives_conversion_but_preserves_coded_samples() {
    let bytes = [
        &IVF[44..286],
        &IVF[44..68],
        &[3, 0x60, 0x60, 0x34],
        &IVF[68..286],
    ]
    .concat();
    let s = open("color.obu", bytes);
    let mut cursor = playback().video();
    let mut pixels = Vec::new();
    let mut hash = Sha256::new();
    for event in s.presentation().displays().iter() {
        let record = s.presentation().action(event.trigger).unwrap().record;
        let frame = ready(cursor.decode_cancellable(&s, record, || false));
        digest(&mut hash, &frame, 8);
        if !pixels.is_empty() {
            let signal = analyzer_core::analysis::VideoColor::new(1, 1, 1, true);
            assert_eq!(frame.color.coded(), signal);
            assert_eq!(frame.color.effective(), signal);
        }
        let p = frame.probe_pixel(0, 0).unwrap();
        pixels.push((p.luma_y, p.rgb.unwrap()));
    }
    assert_eq!(
        format!("{:x}", hash.finalize()),
        "103481ebdb4da63274a94b7d76df92a93138fba854167a77ec0311e4145d9a88"
    );
    assert_eq!(pixels[0].0, 16);
    assert_eq!(pixels[1].0, 16);
    assert_ne!(pixels[0], pixels[1]);
}

#[test]
fn scan_budget_charges_the_entire_tu_including_padding_after_the_picture() {
    for padding in [
        analyzer_playback::MAX_ANALYSIS_RECORDS - 1,
        analyzer_playback::MAX_ANALYSIS_RECORDS,
    ] {
        let bytes = [&IVF[44..286], &[1, 0x64].repeat(padding), &IVF[298..]].concat();
        let s = open("padded.obu", bytes);
        let first = s.presentation().pictures()[0].producer;
        let key = s.presentation().action(first).unwrap().record;
        let (scan, _) = playback().video().decode_for_scan(&s, key, || false);
        if padding < analyzer_playback::MAX_ANALYSIS_RECORDS {
            ready(scan);
        } else {
            let DecodeState::Undecodable { missing_prereq, .. } = scan else {
                panic!("over-budget replay was accepted");
            };
            assert_eq!(missing_prereq.stage(), "picture.seek");
        }
        ready(playback().video().decode_cancellable(&s, key, || false));
    }
}

#[test]
fn av2_replays_in_band_and_out_of_band_mp4_with_composition_offsets() {
    for entry in [Av2SampleEntryKind::Av02, Av2SampleEntryKind::Au02] {
        for fragmented in [false, true] {
            let session = open("video.mp4", build_av2_mp4(entry, fragmented));
            let times: Vec<_> = session
                .presentation()
                .displays()
                .iter()
                .map(|d| {
                    session
                        .display_time(d.id)
                        .unwrap()
                        .checked_micros()
                        .unwrap()
                })
                .collect();
            assert_eq!(
                times,
                [0, 40_000, 80_000],
                "{entry:?}, fragmented={fragmented}"
            );
            verify(&session, 3, 8, AV2_HASH);
        }
    }
}

#[test]
fn av2_clip_keeps_original_sample_entry_timing_and_reordered_pixels() {
    use analyzer_inputs::{ExportRange, FrameKind, Movie, MovieInventory, export_sample_bytes};

    let samples = |s: &AnalysisSession| {
        s.frames
            .iter()
            .filter(|f| f.kind != FrameKind::Config)
            .map(|f| {
                let r = s.mp4_record(f.id).unwrap();
                (
                    r.dts_ns,
                    r.pts_ns,
                    f.kind,
                    s.source.slice_bytes(f.payload_range.clone()).unwrap(),
                )
            })
            .collect::<Vec<_>>()
    };
    for entry in [Av2SampleEntryKind::Av02, Av2SampleEntryKind::Au02] {
        for fragmented in [false, true] {
            let original = open("original.mp4", build_av2_mp4(entry, fragmented));
            let key = original
                .frames
                .iter()
                .position(|f| f.kind == FrameKind::VideoKey)
                .unwrap();
            let dependent = ExportRange {
                start_frame: key + 1,
                end_frame: original.frames.len() - 1,
                snap_to_gop_idr: false,
            };
            assert!(
                original
                    .export_plan(dependent)
                    .unwrap_err()
                    .to_string()
                    .contains("closed random access")
            );
            let snapped = ExportRange {
                snap_to_gop_idr: true,
                ..dependent
            };
            let plan = original.export_plan(snapped).unwrap();
            assert_eq!(plan.output.start_frame, key);
            let clip = open("clip.mp4", export_sample_bytes(&original, snapped).unwrap());
            let description = |s: &AnalysisSession| {
                let desc = s.mp4_description(s.frames.last().unwrap().id).unwrap();
                s.source.slice_bytes(desc.range.clone()).unwrap()
            };
            assert_eq!(description(&original), description(&clip));
            assert_eq!(samples(&original), samples(&clip));
            verify(&clip, 3, 8, AV2_HASH);
            let track = original.frames[key].track_id;
            assert!(original.export_plan(dependent.av2_annex_b(track)).is_err());
            let request = snapped.av2_annex_b(track);
            let plan = original.export_plan(request).unwrap();
            assert!(!plan.is_remux());
            assert_eq!(plan.output.start_frame, key);
            assert_eq!(plan.selected_tracks().unwrap().video, Some(track));
            let bytes = export_sample_bytes(&original, plan.request()).unwrap();
            assert_eq!(plan.total_bytes, bytes.len());
            let ivf = include_bytes!("../../inputs/tests/svt-av2.ivf");
            assert_eq!(bytes.as_ref(), [&ivf[44..286], &ivf[298..]].concat());
            verify(&open("output.av2", bytes), 3, 8, AV2_HASH);
        }
    }
}

// Separate AVM 1.0.0 lossless encodes. Y varies by 40 and the monochrome
// auxiliary varies by 85 every 16 columns. stsd entries live after mdat.
#[test]
fn av2_auxiliary_opacity_follows_the_picture_for_preview_seek_and_thumbnail() {
    use analyzer_inputs::{MovieInventory, record_preview_compatible};
    use analyzer_playback::ChannelView;
    let bytes = include_bytes!("../../inputs/tests/av2-alpha.mp4");
    let session = open("alpha.mp4", &bytes[..]);
    let graph = session.presentation();
    let sample = session
        .frames
        .iter()
        .find(|f| {
            session
                .mp4_av2_alpha(f.track_id)
                .is_some_and(|link| link.auxiliary_sample(f.id).is_some())
        })
        .unwrap();
    let id = sample.id;
    let mask = session
        .mp4_av2_alpha(sample.track_id)
        .unwrap()
        .auxiliary_sample(id)
        .unwrap();
    let display = graph.displays_for_record(id).next().unwrap();
    let mut cursor = playback().video();
    assert!(record_preview_compatible(&session, sample));
    assert!(cursor.supports_thumbnail(&session, id));
    assert!(!cursor.supports_thumbnail(&session, mask));
    assert!(matches!(
        cursor.decode_thumbnail(&session, mask, || false),
        DecodeState::Undecodable { .. }
    ));
    for image in [
        ready(cursor.decode_selection(&session, id, VideoSelection::Display(display.id), || false)),
        ready(cursor.decode_thumbnail(&session, id, || false)),
        ready(playback().video().decode_selection(
            &session,
            id,
            VideoSelection::Picture(display.target.unwrap()),
            || false,
        )),
    ] {
        assert_eq!((image.width(), image.height()), (64, 64));
        let (depth, values) = image.planes.alpha().unwrap();
        assert_eq!(depth, 8);
        let rgb = image.to_bgra(ChannelView::Rgb).unwrap();
        let y = &image.planes.as_u8().unwrap()[0];
        for i in 0..4096 {
            let band = (i % 64 / 16) as u8;
            assert_eq!(y[i], 50 + 40 * band);
            assert_eq!(values[i], u16::from(85 * band));
            assert_eq!(rgb[4 * i + 3], 85 * band);
        }
        assert!(
            image
                .to_bgra(ChannelView::LumaY)
                .unwrap()
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| p[3] == 255)
        );
    }
}

// SVT colour samples have composition times 0, 80, 40 ms. The independent
// AVM monochrome samples have composition times 0, 40, 80 ms.
#[test]
fn av2_an_excluded_instruction_can_release_a_visible_colour_and_opacity_pair() {
    use analyzer_inputs::{MovieInventory, TrackId, record_preview_compatible};
    let source = open(
        "pair.mp4",
        &include_bytes!("../../inputs/tests/av2-alpha-svt.mp4")[..],
    );
    let edited = open("edit.mp4", pair::edited_pair([(40, 7200); 2], 10_800));
    let graph = edited.presentation();
    let event = graph
        .displays()
        .iter()
        .find(|e| graph.action(e.trigger).unwrap().track == TrackId(0))
        .unwrap();
    let trigger = graph.action(event.trigger).unwrap().record;
    let owner = edited.display_clock_record(event.id).unwrap();
    assert_ne!(owner, trigger);
    assert_eq!(
        VideoSelection::for_record(&edited, trigger),
        VideoSelection::Default
    );
    assert!(edited.mp4_av2_preview_alpha(trigger).is_none());
    assert!(edited.mp4_av2_preview_alpha(owner).is_some());
    assert!(!record_preview_compatible(
        &edited,
        edited.frame(trigger).unwrap()
    ));
    let original = source
        .presentation()
        .displays()
        .iter()
        .find(|e| source.display_clock_record(e.id) == Some(owner))
        .unwrap();
    let reference = ready(playback().video().decode_selection(
        &source,
        trigger,
        VideoSelection::Display(original.id),
        || false,
    ));
    let mut cursor = playback().video();
    let image = ready(cursor.decode_selection(
        &edited,
        trigger,
        VideoSelection::Display(event.id),
        || false,
    ));
    assert_eq!(image.pts_ms, 0);
    assert_eq!(reference.pts_ms, 80);
    assert!(image.planes.alpha().is_some());
    assert_eq!(image.planes.alpha(), reference.planes.alpha());
    assert_eq!(av2_digest(image), av2_digest(reference));
    assert!(!cursor.supports_thumbnail(&edited, trigger));
    assert!(matches!(
        cursor.decode_cancellable(&edited, trigger, || false),
        DecodeState::Undecodable { .. }
    ));
}

#[test]
fn av2_default_alpha_checks_the_selected_display_for_reordered_aspect_ratios() {
    use analyzer_inputs::TrackId;
    for delayed_mismatch in [true, false] {
        let s = open(
            "mismatch.mp4",
            pair::pair_with_aspect_mismatch(delayed_mismatch),
        );
        let graph = s.presentation();
        let trigger = graph
            .displays()
            .iter()
            .filter_map(|e| graph.action(e.trigger))
            .rfind(|a| a.track == TrackId(0))
            .unwrap()
            .record;
        let displays: Vec<_> = graph.displays_for_record(trigger).collect();
        let [direct, released] = displays[..] else {
            panic!("Expected two displays")
        };
        let owner = s.display_clock_record(released.id).unwrap();
        assert_ne!(owner, trigger);
        let mut video = playback().video();
        // The primary action and both picture requests stay on their own
        // samples. Only the default and thumbnail select the last release.
        for (id, selection, available) in [
            (
                trigger,
                VideoSelection::Display(direct.id),
                delayed_mismatch,
            ),
            (
                trigger,
                VideoSelection::Action(direct.trigger),
                delayed_mismatch,
            ),
            (
                trigger,
                VideoSelection::Picture(direct.target.unwrap()),
                delayed_mismatch,
            ),
            (
                owner,
                VideoSelection::Picture(released.target.unwrap()),
                !delayed_mismatch,
            ),
        ] {
            let state = video.decode_selection(&s, id, selection, || false);
            if available {
                let image = ready(state);
                assert!(image.planes.alpha().is_some());
                assert_eq!(image.pts_ms, s.frame(id).unwrap().pts_ms);
            } else {
                assert!(matches!(state, DecodeState::Undecodable { .. }));
            }
        }
        let explicit =
            video.decode_selection(&s, trigger, VideoSelection::Display(released.id), || false);
        let preview = video.decode_cancellable(&s, trigger, || false);
        let thumb = video.decode_thumbnail(&s, trigger, || false);
        let (scan, _) = video.decode_for_scan(&s, trigger, || false);
        if delayed_mismatch {
            for state in [explicit, preview, thumb, scan] {
                assert!(matches!(state, DecodeState::Undecodable { .. }));
            }
        } else {
            let expected = ready(explicit);
            assert!(expected.planes.alpha().is_some());
            for image in [ready(preview), ready(thumb), ready(scan)] {
                assert_eq!(image.pts_ms, 80);
                assert!(image.planes.as_u8() == expected.planes.as_u8());
                assert!(image.planes.alpha() == expected.planes.alpha());
            }
        }
        assert_eq!(video.supports_thumbnail(&s, trigger), !delayed_mismatch);
    }
}

#[test]
fn av2_complete_mp4_replays_the_terminal_pair_on_the_edited_colour_clock() {
    use analyzer_inputs::{
        ByteSource, InputOptions, MovieInventory, formats, presentation::DisplayRelease,
    };
    let reference = open(
        "full.mp4",
        &include_bytes!("../../inputs/tests/av2-alpha-svt.mp4")[..],
    );
    let original = reference.presentation();
    // The middle coded colour picture normally appears last, with the
    // third opacity sample. Here it appears at EOF with the second mask.
    let mut colours = original
        .displays()
        .iter()
        .filter(|e| original.action(e.trigger).unwrap().track == analyzer_inputs::TrackId(0));
    let source = |e: &analyzer_inputs::presentation::DisplayEvent| {
        ready(playback().video().decode_selection(
            &reference,
            original.action(e.trigger).unwrap().record,
            VideoSelection::Display(e.id),
            || false,
        ))
    };
    let mask = source(colours.nth(1).unwrap());
    let colour = av2_digest(source(colours.next().unwrap()));
    for (edit, pts) in [(None, 40), (Some(3600), 0)] {
        let whole = InputOptions::default()
            .with_av2_complete_stream()
            .open_source(
                ByteSource::from_bytes("complete.mp4", pair::pair_with_tail(edit)),
                formats::MP4,
            )
            .unwrap();
        let graph = whole.presentation();
        let event = graph
            .displays()
            .iter()
            .find(|e| e.release == DisplayRelease::EndOfBitstream)
            .unwrap();
        let trigger = graph.action(event.trigger).unwrap().record;
        assert!(whole.mp4_av2_preview_alpha(trigger).is_some());
        let mut video = playback().video();
        for _ in 0..2 {
            let frame = ready(video.decode_selection(
                &whole,
                trigger,
                VideoSelection::Display(event.id),
                || false,
            ));
            assert_eq!(frame.pts_ms, pts);
            assert!(frame.planes.alpha().is_some());
            assert_eq!(frame.planes.alpha(), mask.planes.alpha());
            assert_eq!(av2_digest(frame), colour);
        }
    }
}

#[test]
fn av2_auxiliary_tracks_the_display_clock_across_reordered_pictures() {
    use analyzer_inputs::{ExportRange, MovieInventory, TrackId, export_sample_bytes};
    for (file, count_expected, video_digest, mask_digest) in [
        (
            &include_bytes!("../../inputs/tests/av2-alpha-svt.mp4")[..],
            3,
            AV2_HASH,
            "876767d7962807ab71a7e07fa646e7f5432240979e193fdf1a6096001b3ae341",
        ),
        // Twelve AVM colour samples and an independent monochrome sequence
        // with hidden references and four explicit show-existing frames.
        (
            &include_bytes!("../../inputs/tests/av2-alpha-overlay.mp4")[..],
            12,
            "056c227d3ed206aee6650bb809bfbe5600db822d62e24e34247b9411a54226d0",
            "13d65f48e32005b559c716c11a0e1e13786340f9a9f22f50437e40498802469d",
        ),
        // The same AVM planes with immediate colour output and delayed
        // opacity. The opacity producer and its release can be different.
        (
            &include_bytes!("../../inputs/tests/av2-alpha-late.mp4")[..],
            12,
            "056c227d3ed206aee6650bb809bfbe5600db822d62e24e34247b9411a54226d0",
            "13d65f48e32005b559c716c11a0e1e13786340f9a9f22f50437e40498802469d",
        ),
    ] {
        let check = |s: &AnalysisSession| {
            let graph = s.presentation();
            let mut cursor = playback().video();
            let mut colour = Sha256::new();
            let mut alpha = Sha256::new();
            let mut count = 0;
            let mut last = 0;
            for event in graph.displays().iter() {
                let trigger = graph.action(event.trigger).unwrap().record;
                let f = s.frame(trigger).unwrap();
                if f.track_id != TrackId(0) {
                    continue;
                }
                let owner = s.display_clock_record(event.id).unwrap();
                let mask = s.mp4_av2_preview_alpha(owner).unwrap_or_else(|| {
                    panic!("unpaired sample {owner:?}, diagnostics {:?}", s.diagnostics)
                });
                assert_eq!(s.frame(owner).unwrap().pts_ms, count * 40);
                assert_eq!(s.frame(mask).unwrap().pts_ms, count * 40);
                let select = VideoSelection::Display(event.id);
                let image = ready(cursor.decode_selection(s, trigger, select, || false));
                assert_eq!(image.pts_ms, count * 40);
                digest(&mut colour, &image, 8);
                let (depth, samples) = image.planes.alpha().unwrap();
                assert_eq!(depth, 8);
                alpha.update(
                    samples
                        .iter()
                        .map(|&v| u8::try_from(v).unwrap())
                        .collect::<Vec<_>>(),
                );
                let fresh = ready(
                    playback()
                        .video()
                        .decode_selection(s, trigger, select, || false),
                );
                assert_eq!(fresh.planes.alpha(), image.planes.alpha());
                count += 1;
                last = last.max(f.index);
            }
            assert_eq!(count, count_expected);
            // avmdec --rawvideo results, in output order, before multiplexing.
            assert_eq!(format!("{:x}", colour.finalize()), video_digest);
            assert_eq!(format!("{:x}", alpha.finalize()), mask_digest);
            ExportRange {
                start_frame: 0,
                end_frame: last,
                snap_to_gop_idr: true,
            }
        };
        let source = open("overlays.mp4", file);
        let range = check(&source);
        let exported = export_sample_bytes(&source, range).unwrap();
        check(&open("copy.mp4", exported));
    }
}

#[test]
fn first_msdo_warm_open_requires_the_original_x_and_replays_all_leading_frames() {
    use analyzer_inputs::{AnalyzerError, ByteSource, InputOptions, formats};
    use open_multistream::{RAMP, SWAPPED, TD, closed, upper};

    let start = |key: &[u8]| [TD, key, TD, SWAPPED, &closed(8), &upper(&RAMP[78..206])].concat();
    let whole = |data: Vec<u8>| {
        InputOptions::default()
            .with_av2_complete_stream()
            .open_source(
                ByteSource::from_bytes("assigned", data.into()),
                formats::AV2_OBU,
            )
    };
    // [1, 0] puts X1 in decoder 0. An earlier X0 key cannot authorize
    // this X1 OLK, even though X0 also used decoder 0 before the MSDO.
    assert!(matches!(
        whole(start(&closed(0))),
        Err(AnalyzerError::InvalidRange(_))
    ));

    let bytes = [start(&upper(&closed(0))), upper(&RAMP[206..])].concat();
    let cut = open("assigned.obu", bytes.clone());
    let session = whole(bytes).unwrap();
    let graph = session.presentation();
    assert_eq!(cut.presentation().pictures(), graph.pictures());
    assert!(
        cut.presentation().displays().iter().eq(graph
            .displays()
            .iter()
            .take(cut.presentation().displays().len()))
    );
    let mut video = playback().video();
    let mut hash = Sha256::new();
    for event in graph.displays() {
        let trigger = graph.action(event.trigger).unwrap().record;
        let selection = VideoSelection::Display(event.id);
        let hot = ready(video.decode_selection(&session, trigger, selection, || false));
        let cold = ready(
            playback()
                .video()
                .decode_selection(&session, trigger, selection, || false),
        );
        assert_eq!(hot.planes.as_u8(), cold.planes.as_u8());
        for plane in hot.planes.as_u8().unwrap() {
            hash.update(plane);
        }
    }
    // AVM 1.0.0 rawvideo, §7.1 extracted streams. The X0 CLK is
    // displayed immediately after X1's first 64x64 monochrome picture.
    assert_eq!(graph.displays().len(), 13);
    assert_eq!(
        format!("{:x}", hash.finalize()),
        "d684f3eb1c00039541e647c89e83031b332893889843e0e83629c4f3edac4634"
    );
}
