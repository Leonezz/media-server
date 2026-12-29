//! AVM 1.0.0 luma leaves, sampled before its reference-buffer update.
//! Frame indices here are in coding order, including hidden producers.
use super::*;
use analyzer_core::SubUnitId;
use analyzer_playback::{
    Av2Blocks,
    model::{Av2Prediction, Av2Translation},
};

fn decode_picture(s: &AnalysisSession, index: usize) -> DecodedVideoFrame {
    let graph = s.presentation();
    let target = &graph.pictures()[index];
    let record = graph.action(target.producer).unwrap().record;
    ready(playback().video().decode_selection(
        s,
        record,
        VideoSelection::Picture(target.id),
        || false,
    ))
}

fn leaves(image: &DecodedVideoFrame) -> &dyn Av2Blocks {
    assert!(image.block_error.is_none(), "{:?}", image.block_error);
    let map = image.blocks.as_ref().unwrap();
    assert!(!map.supports_sample_trace());
    let units = map.av2_blocks().unwrap();
    let mut area = 0;
    for leaf in units.visible() {
        let r = leaf.rect;
        area += r.width * r.height;
        assert_eq!(units.at(r.x, r.y), Some(leaf));
        assert_eq!(units.at(r.x + r.width - 1, r.y + r.height - 1), Some(leaf));
        let sb = map.region_at(r.x, r.y).unwrap();
        assert_eq!(sb.unit, Some(leaf.unit_id));
        assert_eq!(sb.rect, leaf.superblock);
    }
    assert_eq!(area, image.width() * image.height());
    assert_eq!(units.at(image.width(), 0), None);
    assert_eq!(units.at(0, image.height()), None);
    units
}

const GLOBAL_OPS: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-global-ops.obu");

fn global_point(
    bytes: Bytes,
    format: analyzer_core::InputFormat,
    complete: bool,
) -> AnalysisSession {
    use analyzer_inputs::{ByteSource, InputOptions};
    let options = InputOptions::default()
        .with_av2_operating_point(InputOptions::parse_av2_operating_point("31:1:0").unwrap());
    let options = if complete {
        options.with_av2_complete_stream()
    } else {
        options
    };
    options
        .open_source(ByteSource::from_bytes("global", bytes), format)
        .unwrap()
}

#[test]
fn selected_blocks_are_bound_to_the_source_instruction_before_filtering() {
    let s = global_point(
        Bytes::from_static(GLOBAL_OPS),
        analyzer_inputs::formats::AV2_OBU,
        true,
    );
    // AVM global OPS 1 keeps M0 of stream 0 and both layers of stream 1.
    // The removed M1 instruction precedes the other stream in every TU.
    for (index, offset) in [58, 135, 168, 182, 207, 220, 235, 250, 258]
        .into_iter()
        .enumerate()
    {
        let frame = decode_picture(&s, index);
        // The last TU synthesizes a TIP on each retained layer.
        if index >= 6 {
            assert!(frame.blocks.is_none());
            let error = frame.block_error.unwrap();
            assert_eq!(error.stage(), "av2.blocks");
            let [id] = s.frame(error.frame_id()).unwrap().sub_units[..] else {
                panic!("expected one physical OBU")
            };
            assert_eq!(s.sub_unit(id).unwrap().byte_range.start, offset);
            continue;
        }
        let unit = leaves(&frame).at(0, 0).unwrap().unit_id;
        assert_eq!(
            s.sub_unit(unit).unwrap().byte_range.start,
            offset,
            "picture {index}"
        );
    }
}

#[test]
fn an_entire_ivf_record_filtered_by_the_global_point_preserves_both_streams() {
    // Move just stream 0's M1 into its own TU between the two active streams.
    // Keep it as a real IVF record with a timestamp and a physical delimiter.
    let raw = GLOBAL_OPS;
    let skipped = [&raw[..2], &raw[194..207]].concat();
    let peer = [&raw[..2], &raw[207..233]].concat();
    let ivf = ivf64(&[&raw[..180], &raw[180..194], &skipped, &peer, &raw[233..]]);
    for complete in [false, true] {
        let s = global_point(ivf.clone(), analyzer_inputs::formats::IVF, complete);
        let graph = s.presentation();
        assert_eq!(graph.pictures().len(), 9);
        assert_eq!(graph.displays().len(), 9);
        assert_eq!(graph.actions_for_record(s.frames[2].id).count(), 0);
        let mut cursor = playback().video();
        let mut hashes = [Sha256::new(), Sha256::new()];
        for event in graph.displays() {
            let picture = graph.picture(event.target.unwrap()).unwrap();
            let x = picture.layer.unwrap().extended.unwrap();
            let trigger = graph.action(event.trigger).unwrap().record;
            let selection = VideoSelection::Display(event.id);
            let hot = ready(cursor.decode_selection(&s, trigger, selection, || false));
            let cold = ready(
                playback()
                    .video()
                    .decode_selection(&s, trigger, selection, || false),
            );
            assert_eq!(hot.planes.as_u8(), cold.planes.as_u8());
            for plane in hot.planes.as_u8().unwrap() {
                hashes[usize::from(x)].update(plane);
            }
        }
        // Independent AVM 1.0.0 global OPS 1, point 0 results per output stream.
        assert_eq!(
            hashes.map(|h| format!("{:x}", h.finalize())),
            [
                "b0840e080d857f89a74c6edbc51b5d8052d38283db9a71bf68640ebe29e6d212",
                "ed235f40160ee4c64618bbe92c5d9e23251b167895471bf71b011fe5abe8b6a5",
            ]
        );
    }
}

#[test]
fn native_luma_decisions_retain_original_obu_and_pre_refresh_reference() {
    let s = open("svt.ivf", IVF);
    let key = decode_picture(&s, 0);
    let units = leaves(&key);
    assert_eq!(units.visible().count(), 87);
    let first = units.at(0, 0).unwrap();
    assert_eq!(
        (first.rect.width, first.rect.height, first.q_index),
        (16, 16, 58)
    );
    assert_eq!(first.prediction, Av2Prediction::Intra);
    assert_eq!(first.intra_mode, Some(0));
    assert_eq!(first.references, [None; 2]);
    assert_eq!(units.at(64, 0).unwrap().q_index, 67);
    assert_eq!(first.unit_id, SubUnitId(2));
    assert_eq!(s.sub_unit(first.unit_id).unwrap().frame_id, s.frames[0].id);
    let second = decode_picture(&s, 1);
    let inter = leaves(&second);
    assert_eq!(inter.visible().count(), 4);
    for (x, y, dx_8, dy_8) in [(0, 0, 0, 128), (127, 95, -256, -256)] {
        let block = inter.at(x, y).unwrap();
        assert_eq!(block.unit_id, SubUnitId(4));
        assert_eq!(block.inter_mode, Some(15));
        assert_eq!(block.q_index, 120);
        let reference = block.references[0].unwrap();
        assert_eq!(
            (reference.ref_idx, reference.slot, reference.source),
            (0, 0, first.unit_id)
        );
        assert!(!reference.scaled);
        assert_eq!(reference.translation, Some(Av2Translation { dx_8, dy_8 }));
        assert_eq!(block.references[1], None);
    }
    let thumbnail = ready(
        playback()
            .video()
            .decode_thumbnail(&s, s.frames[0].id, || false),
    );
    assert!(thumbnail.blocks.is_none() && thumbnail.block_error.is_none());
    assert_eq!(thumbnail.planes.as_u8(), key.planes.as_u8());
}

#[test]
fn tile_group_boundary_selects_the_continuation_obu() {
    let s = open(
        "tile-groups.ivf",
        include_bytes!("../../../../codec/av2/tests/data/avm-tile-groups.ivf").as_slice(),
    );
    for (i, count) in [148, 164, 80].into_iter().enumerate() {
        let image = decode_picture(&s, i);
        let units = leaves(&image);
        assert_eq!(units.visible().count(), count);
        let a = units.at(255, 0).unwrap();
        let b = units.at(256, 0).unwrap();
        assert_eq!((a.tile, b.tile), (0, 1));
        assert_eq!(
            (a.unit_id, b.unit_id),
            (SubUnitId(2 + 3 * i as u32), SubUnitId(3 + 3 * i as u32))
        );
        let first = s.sub_unit(a.unit_id).unwrap();
        let next = s.sub_unit(b.unit_id).unwrap();
        assert_eq!(first.frame_id, next.frame_id);
        assert!(first.byte_range.end <= next.byte_range.start);
    }
}

#[test]
fn references_distinguish_scaled_motion_from_a_same_resolution_displacement() {
    let s = open(
        "scaled.obu",
        include_bytes!("../../../../codec/av2/tests/data/avm-mlayer-scaled.obu").as_slice(),
    );
    let base = decode_picture(&s, 0);
    let upper = decode_picture(&s, 1);
    let r = leaves(&upper).at(0, 0).unwrap().references[0].unwrap();
    assert_eq!((base.width(), upper.width()), (32, 64));
    assert_eq!(r.source, leaves(&base).at(0, 0).unwrap().unit_id);
    assert!(r.scaled);
    assert_eq!(r.translation, Some(Av2Translation { dx_8: -8, dy_8: 0 }));
    let s = open(
        "bru.obu",
        include_bytes!("../../../../codec/av2/tests/data/avm-bru-tiles-10.obu").as_slice(),
    );
    let picture = decode_picture(&s, 3);
    let block = leaves(&picture).at(192, 0).unwrap();
    assert_eq!(
        (block.tile, block.q_index, block.inter_mode),
        (1, 186, Some(15))
    );
    assert!(block.skip_txfm);
    let r = block.references[0].unwrap();
    assert_eq!((r.ref_idx, r.slot), (2, 1));
    assert!(!r.scaled);
    assert_eq!(r.translation, Some(Av2Translation { dx_8: 0, dy_8: 0 }));
    let s = open(
        "high.obu",
        include_bytes!("../../../../codec/av2/tests/data/avm-q-258.obu").as_slice(),
    );
    assert_eq!(
        leaves(&decode_picture(&s, 0)).at(0, 0).unwrap().q_index,
        258
    );
}

#[test]
fn show_existing_and_implicit_release_keep_the_hidden_producers_own_blocks() {
    let s = open("repeat.ivf", build_av2_repeat_ivf(1));
    let graph = s.presentation();
    let source = decode_picture(&s, 1);
    let expected = leaves(&source).visible().collect::<Vec<_>>();
    let mut cursor = playback().video();
    let hidden = graph.action(graph.pictures()[1].producer).unwrap().record;
    let uses = cursor.scan_pictures(&s, hidden, || false).unwrap().unwrap();
    assert_eq!(uses.len(), 1);
    assert_eq!(uses[0].picture, graph.pictures()[1].id);
    assert_eq!(uses[0].references, [graph.pictures()[0].id]);
    let release = graph.action(graph.displays()[2].trigger).unwrap().record;
    assert!(
        cursor
            .scan_pictures(&s, release, || false)
            .unwrap()
            .unwrap()
            .is_empty()
    );
    for i in [2, 1, 2] {
        let event = &graph.displays()[i];
        let trigger = graph.action(event.trigger).unwrap().record;
        let image =
            ready(
                cursor.decode_selection(&s, trigger, VideoSelection::Display(event.id), || false),
            );
        assert_eq!(leaves(&image).visible().collect::<Vec<_>>(), expected);
        assert_ne!(s.sub_unit(expected[0].unit_id).unwrap().frame_id, trigger);
    }
}

#[test]
fn synthesized_tip_retains_pixels_and_reports_only_the_unavailable_observation() {
    let s = open(
        "tip.obu",
        include_bytes!("../../../../codec/av2/tests/data/avm-mlayer-edge.obu").as_slice(),
    );
    let g = s.presentation();
    for i in [4, 6] {
        let image = decode_picture(&s, i);
        assert!(image.probe_pixel(0, 0).is_some());
        assert!(image.blocks.is_none());
        let err = image.block_error.unwrap();
        assert_eq!(err.stage(), "av2.blocks");
        assert_eq!(
            err.frame_id(),
            g.action(g.pictures()[i].producer).unwrap().record
        );
    }
    leaves(&decode_picture(&s, 5));
    // TIP has no coded blocks. Its ordered past and future producers
    // are still known, including the earlier TIP at picture 4.
    let mut cursor = playback().video();
    for (i, pair) in [(4, [2, 0]), (6, [4, 2])] {
        let record = g.action(g.pictures()[i].producer).unwrap().record;
        let uses = cursor.scan_pictures(&s, record, || false).unwrap().unwrap();
        assert_eq!(uses.len(), 1);
        assert_eq!(uses[0].picture, g.pictures()[i].id);
        assert_eq!(
            uses[0].references,
            pair.map(|id: usize| g.pictures()[id].id)
        );
    }
}
