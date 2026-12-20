// Generated with FFmpeg testsrc2 at 66x50, 10 fps, libvpx-vp9 -threads 1
// -deadline good -cpu-used 2 -b:v 96k -g 4 -auto-alt-ref 0 -lag-in-frames 0.
// Seven 8-bit frames, four each at 10 and 12 bits (profile 2).
// vp9-refs.ivf uses the first four packets of a 40-frame 128x98@24 two-pass
// encode, -cpu-used 0 -b:v 72k -g 40 -auto-alt-ref 1 -lag-in-frames 25,
// then triggers for slots 2 (hidden ALTREF) and 1 (key). Reference planes:
// ffmpeg -i <file>.ivf -fps_mode passthrough -f rawvideo <file>.yuv
// in native yuv420p / yuv420p10le / yuv420p12le order.
use analyzer_core::{AnalysisSession, FrameId, presentation::PictureId};
use analyzer_decode::{DecodeState, DecodedVideoFrame, VideoDecoder, playback};
use analyzer_inputs::Inputs;
use analyzer_playback::reconstruction::{Component, ResidualSource};
use tokio_util::bytes::Bytes;

const VIDEO: &[u8] = include_bytes!("vp9.ivf");
const REFS: &[u8] = include_bytes!("vp9-refs.ivf");
const PLANES: &[u8] = include_bytes!("vp9-refs.yuv");

fn open(data: impl Into<Bytes>) -> AnalysisSession {
    Inputs::from_bytes("test.ivf", data.into(), None).unwrap()
}
fn ready(state: DecodeState) -> DecodedVideoFrame {
    let DecodeState::Ready(frame) = state else {
        panic!("Expected an exact display, got {state:?}")
    };
    frame
}
fn check(
    frame: &DecodedVideoFrame,
    index: usize,
    bytes: &[u8],
    width: u32,
    height: u32,
    depth: u8,
) {
    assert_eq!(
        (frame.width, frame.height, frame.source_bit_depth),
        (width, height, depth)
    );
    let n = (width * height) as usize;
    let step = if depth == 8 { 1 } else { 2 };
    let mut expected = bytes[index * n * 3 / 2 * step..][..n * 3 / 2 * step]
        .chunks_exact(step)
        .map(|pair| {
            if step == 1 {
                pair[0]
            } else {
                (u16::from_le_bytes([pair[0], pair[1]]) >> (depth - 8)) as u8
            }
        });
    for (data, size) in [
        (&frame.y_plane, n),
        (&frame.u_plane, n / 4),
        (&frame.v_plane, n / 4),
    ] {
        assert_eq!(data.len(), size);
        assert!(
            data.iter().copied().eq(expected.by_ref().take(size)),
            "frame {index}, depth {depth}"
        );
    }
    assert_eq!(
        frame.yuv_at(width - 1, height - 1),
        Some([
            frame.y_plane[n - 1],
            frame.u_plane[n / 4 - 1],
            frame.v_plane[n / 4 - 1]
        ])
    );
}
#[test]
fn profile_0_and_2_previews_and_thumbnails_follow_native_planes_after_seeks() {
    let mut cursor = playback().video();
    for (data, bytes, depth) in [
        (VIDEO, include_bytes!("vp9.yuv").as_slice(), 8),
        (
            include_bytes!("vp9-10.ivf").as_slice(),
            include_bytes!("vp9-10.yuv").as_slice(),
            10,
        ),
        (
            include_bytes!("vp9-12.ivf").as_slice(),
            include_bytes!("vp9-12.yuv").as_slice(),
            12,
        ),
    ] {
        let s = open(data);
        let count = s.frames.len();
        assert_eq!(count, if depth == 8 { 7 } else { 4 });
        for i in (0..count).chain([0, count - 1, 2, 1]) {
            let id = FrameId(i as u32);
            let f = ready(cursor.decode_frame(&s, id));
            assert_eq!(f.pts_ms, i as i64 * 100);
            check(&f, i, bytes, 66, 50, depth);
            assert!(f.blocks.is_some());
            assert!(cursor.supports_thumbnail(&s, id));
            let t = ready(cursor.decode_thumbnail(&s, id, || false));
            check(&t, i, bytes, 66, 50, depth);
            assert!(t.blocks.is_none());
        }
    }
}

#[test]
fn superframe_hidden_update_and_display_triggers_preserve_offsets_and_timing() {
    let s = open(REFS);
    let mut cursor = playback().video();
    assert_eq!(s.frames.len(), 6);
    let graph = s.presentation();
    let actions: Vec<_> = graph.actions_for_record(FrameId(1)).collect();
    assert_eq!(actions.len(), 2);
    assert_eq!(actions[0].display, None);
    assert!(actions[1].display.is_some());
    for i in [0, 1, 2, 3, 4, 5, 1, 4, 2, 0] {
        let id = FrameId(i);
        let f = ready(cursor.decode_frame(&s, id));
        check(&f, i as usize, PLANES, 128, 98, 8);
        assert_eq!(f.pts_ms, s.frame(id).unwrap().pts_ms);
        let expected = match i {
            4 => actions[0].units[0],
            5 => s.frames[0].sub_units[0],
            1 => actions[1].units[0],
            _ => s.frames[i as usize].sub_units[0],
        };
        assert_eq!(
            f.blocks.unwrap().region_at(0, 0).unwrap().unit,
            Some(expected)
        );
        assert!(cursor.supports_thumbnail(&s, id));
        check(
            &ready(cursor.decode_thumbnail(&s, id, || false)),
            i as usize,
            PLANES,
            128,
            98,
            8,
        );
    }
    let id = FrameId(1);
    for bad in [
        actions[0].id,
        graph.actions_for_record(FrameId(0)).next().unwrap().id,
    ] {
        assert!(matches!(
            cursor.decode_selection(&s, id, Some(bad), || false),
            DecodeState::Undecodable { .. }
        ));
    }
    let display = ready(cursor.decode_selection(&s, id, Some(actions[1].id), || false));
    check(&display, 1, PLANES, 128, 98, 8);
    let uses = cursor.scan_pictures(&s, id, || false).unwrap().unwrap();
    assert_eq!(uses.len(), 2);
    assert_eq!(uses[0].picture, PictureId(1));
    assert_eq!(uses[0].references, [PictureId(0)]);
    assert_eq!(uses[1].picture, PictureId(2));
    assert_eq!(uses[1].references, [PictureId(0), PictureId(1)]);
    assert!(
        cursor
            .scan_pictures(&s, FrameId(4), || false)
            .unwrap()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn two_displays_in_a_record_can_be_selected_independently() {
    let original = open(REFS);
    let mut bytes = REFS[..original.frames[4].payload_range.start - 12].to_vec();
    let group = [0x8a, 0x89, 0xc1, 1, 1, 0xc1];
    bytes.extend_from_slice(&6u32.to_le_bytes());
    bytes.extend_from_slice(&4u64.to_le_bytes());
    bytes.extend_from_slice(&group);
    bytes.extend_from_slice(&REFS[original.frames[5].payload_range.start - 12..]);
    let s = open(bytes);
    let id = FrameId(4);
    let actions: Vec<_> = s.presentation().actions_for_record(id).collect();
    assert_eq!(actions.len(), 2);
    let mut c = playback().video();
    for (selected, idx) in [
        (Some(actions[0].id), 4),
        (Some(actions[1].id), 5),
        (None, 5),
        (Some(actions[0].id), 4),
    ] {
        let f = ready(c.decode_selection(&s, id, selected, || false));
        check(&f, idx, PLANES, 128, 98, 8);
        assert_eq!(f.pts_ms, s.frames[4].pts_ms);
    }
    check(
        &ready(c.decode_frame(&s, FrameId(5))),
        5,
        PLANES,
        128,
        98,
        8,
    );
}

#[test]
fn cancellation_and_damage_discard_advanced_state_and_recover_at_a_key() {
    let s = open(VIDEO);
    let mut c = playback().video();
    let mut polls = 0;
    assert!(matches!(
        c.decode_cancellable(&s, FrameId(3), || {
            polls += 1;
            polls >= 9
        }),
        DecodeState::Undecodable { .. }
    ));
    check(
        &ready(c.decode_frame(&s, FrameId(3))),
        3,
        include_bytes!("vp9.yuv"),
        66,
        50,
        8,
    );
    let mut bytes = VIDEO.to_vec();
    bytes[s.frames[1].payload_range.clone()].fill(0);
    let damaged = open(bytes);
    for id in [1, 2, 3] {
        assert!(matches!(
            c.decode_frame(&damaged, FrameId(id)),
            DecodeState::Undecodable { .. }
        ));
    }
    check(
        &ready(c.decode_frame(&damaged, FrameId(5))),
        5,
        include_bytes!("vp9.yuv"),
        66,
        50,
        8,
    );
}

fn native_planes(data: &'static [u8], bytes: &[u8], depth: u8, indices: &[u32]) {
    let s = open(data);
    let mut c = playback().video();
    let mut counts = [0usize; 7];
    for &i in indices {
        let frame = ready(c.decode_frame(&s, FrameId(i)));
        let map = frame.blocks.as_ref().unwrap();
        let probe = map.regions().unwrap();
        assert!(probe.layout((frame.width, 0)).is_none());
        let n = (frame.width * frame.height) as usize;
        let stride = if depth == 8 { 1 } else { 2 };
        let raw = &bytes[i as usize * n * 3 / 2 * stride..];
        for component in Component::ALL {
            let (w, h) = if component == Component::Y {
                (frame.width, frame.height)
            } else {
                (frame.width / 2, frame.height / 2)
            };
            let offset = match component {
                Component::Y => 0,
                Component::Cb => n,
                Component::Cr => n + n / 4,
            };
            for y in 0..h {
                for x in 0..w {
                    let point = if component == Component::Y {
                        (x, y)
                    } else {
                        (x * 2, y * 2)
                    };
                    let trace = probe.sample(point, component).unwrap_or_else(|e| {
                        panic!(
                            "depth {depth} frame {i} {component:?} {point:?}: {e:?} {:?}",
                            probe.details(point)
                        )
                    });
                    let b = &trace.block;
                    let at = trace.selected;
                    assert_eq!(b.rect.x + at as u32 % b.rect.width, x);
                    assert_eq!(b.rect.y + at as u32 / b.rect.width, y);
                    let before = b.pre_filter[at];
                    assert_eq!(
                        (i32::from(b.predictor[at]) + b.residual[at]).clamp(0, (1 << depth) - 1),
                        i32::from(before)
                    );
                    let final_value = trace.stages.last().map_or(before, |stage| stage.values[at]);
                    let j = stride * (offset + (y * w + x) as usize);
                    let expected = if depth == 8 {
                        u16::from(raw[j])
                    } else {
                        u16::from_le_bytes([raw[j], raw[j + 1]])
                    };
                    assert_eq!(final_value, expected, "{i} {component:?} ({x},{y})");
                    counts[0] += usize::from(matches!(b.source, ResidualSource::Coded(_)));
                    counts[1] += usize::from(b.residual[at] < 0);
                    counts[2] += usize::from(final_value != before);
                    counts[3] += usize::from(trace.inputs.len() == 2);
                    counts[4] += usize::from(
                        trace
                            .inputs
                            .iter()
                            .any(|input| input.reads.iter().any(|r| r.extended_from.is_some())),
                    );
                    counts[5] += usize::from(
                        trace
                            .inputs
                            .iter()
                            .any(|input| input.picture.is_some() && input.reads.len() > 1),
                    );
                    counts[6] +=
                        usize::from(trace.inputs.iter().any(|input| !input.defaults.is_empty()));
                }
            }
        }
    }
    assert!(counts[..3].iter().all(|&x| x > 0));
    assert!(counts[4] > 0 && counts[6] > 0);
    if data == REFS {
        assert!(counts[3] > 0 && counts[5] > 0);
    }
}
#[test]
fn native_samples_include_clipping_rounding_and_filtering() {
    native_planes(VIDEO, include_bytes!("vp9.yuv"), 8, &[0, 1, 2, 3, 4, 5, 6]);
    native_planes(
        include_bytes!("vp9-10.ivf"),
        include_bytes!("vp9-10.yuv"),
        10,
        &[0, 1, 2, 3],
    );
    native_planes(
        include_bytes!("vp9-12.ivf"),
        include_bytes!("vp9-12.yuv"),
        12,
        &[0, 1, 2, 3],
    );
    native_planes(REFS, PLANES, 8, &[0, 1, 2, 3, 4, 5]);
    native_planes(
        include_bytes!("vp9-segments.ivf"),
        include_bytes!("vp9-segments.yuv"),
        8,
        &[0, 1, 2],
    );
}

#[test]
fn known_intra_and_compound_points_retain_each_source_before_rounding() {
    use analyzer_playback::reconstruction::TransformKind;
    let mut c = playback().video();
    let key = ready(c.decode_frame(&open(VIDEO), FrameId(0)));
    let map = key.blocks.as_ref().unwrap().regions().unwrap();
    let a = map.sample((32, 12), Component::Y).unwrap();
    assert_eq!(map.details((32, 12)).unwrap().mode, "D135_PRED");
    assert_eq!(
        (
            a.block.predictor[0],
            a.block.residual[0],
            a.block.pre_filter[0]
        ),
        (125, -57, 68)
    );
    assert_eq!(
        a.inputs[0].reads.iter().map(|r| r.at).collect::<Vec<_>>(),
        [(31, 12), (31, 11), (32, 11)]
    );
    let ResidualSource::Coded(tx) = a.block.source else {
        panic!("expected coefficients")
    };
    assert_eq!(tx.kind, TransformKind::Named("ADST_ADST"));
    assert_eq!((tx.levels[0], tx.dequantized.unwrap()[0]), (-11, -385));

    let s = open(REFS);
    let f = ready(c.decode_frame(&s, FrameId(1)));
    let map = f.blocks.as_ref().unwrap().regions().unwrap();
    let point = (80, 64);
    let layout = map.layout(point).unwrap();
    assert_eq!(
        (
            layout.prediction.width,
            layout.prediction.height,
            layout.transform.width
        ),
        (8, 8, 4)
    );
    let info = map.details(point).unwrap();
    assert_eq!(info.picture, PictureId(2));
    assert_eq!(info.mode, "NEARESTMV");
    assert_eq!(info.slots.len(), 8);
    assert_eq!(info.slots[0].before, Some(PictureId(0)));
    assert_eq!(info.slots[0].after, Some(PictureId(2)));
    assert!(info.slots[1].motion.is_none());
    assert_eq!(info.slots[2].before, Some(PictureId(1)));
    assert_eq!(info.slots[2].after, Some(PictureId(1)));
    let mut vectors = vec![];
    map.visit_motion(point, &mut |m| vectors.push((m.delta, m.denominator.get())));
    assert_eq!(vectors, [([0, -16], 8), ([0, 16], 8)]);
    let trace = map.sample(point, Component::Y).unwrap();
    assert_eq!(trace.inputs.len(), 2);
    for (src, pic, y, v) in [
        (&trace.inputs[0], 0, 62, 122),
        (&trace.inputs[1], 1, 66, 106),
    ] {
        assert_eq!(src.picture, Some(PictureId(pic)));
        assert_eq!(src.prediction, Some(v));
        assert_eq!(src.reads.len(), 1);
        assert_eq!((src.reads[0].at, src.reads[0].value), ((80, y), v));
        assert_eq!(src.source_patch.as_ref().unwrap()[0], v);
    }
    assert_eq!(
        (
            trace.block.predictor[0],
            trace.block.residual[0],
            trace.block.pre_filter[0]
        ),
        (114, -26, 88)
    );
    assert_eq!(trace.stages.last().unwrap().values[0], 88);
    let cb = map.sample(point, Component::Cb).unwrap();
    assert_eq!(
        (
            cb.inputs[0].prediction,
            cb.inputs[1].prediction,
            cb.block.predictor[0]
        ),
        (Some(183), Some(180), 182)
    );

    let fractional = ready(c.decode_frame(&s, FrameId(2)));
    let sample = fractional
        .blocks
        .unwrap()
        .regions()
        .unwrap()
        .sample(point, Component::Cb)
        .unwrap();
    assert_eq!(
        (
            sample.inputs.len(),
            sample.inputs[0].reads.len(),
            sample.block.predictor[0]
        ),
        (1, 64, 184)
    );
    let repeat = ready(c.decode_frame(&s, FrameId(4)));
    let info = repeat
        .blocks
        .unwrap()
        .regions()
        .unwrap()
        .details(point)
        .unwrap();
    assert_eq!(info.picture, PictureId(1));
    assert_eq!(
        info.fields[0],
        ("show_existing_frame", "slot 2 → P1".into())
    );
    assert_eq!(info.slots[2].before, Some(PictureId(0)));
    assert_eq!(info.slots[2].after, Some(PictureId(1)));
}

#[test]
fn segmentation_changes_the_quantizer_per_block() {
    // As vp9.ivf, using -aq-mode 1 -b:v 36k.
    let s = open(include_bytes!("vp9-segments.ivf").as_slice());
    let f = ready(playback().video().decode_frame(&s, FrameId(0)));
    let probe = f.blocks.as_ref().unwrap().regions().unwrap();
    let mut pairs = std::collections::BTreeSet::new();
    for y in (0..f.height).step_by(4) {
        for x in (0..f.width).step_by(4) {
            let d = probe.details((x, y)).unwrap();
            let field = |key| {
                d.fields
                    .iter()
                    .find(|(k, _)| *k == key)
                    .unwrap()
                    .1
                    .parse::<u8>()
                    .unwrap()
            };
            pairs.insert((field("segment_id"), field("Q index")));
        }
    }
    assert!(pairs.into_iter().eq([(0, 9), (3, 33), (4, 47)]));
}

#[test]
fn profile_one_and_empty_slots_preserve_syntax_without_substitute_pixels() {
    use analyzer_core::EntityAnchor;
    use analyzer_inputs::inspect_lineage_node;
    let mut c = playback().video();
    // Single 34x26 testsrc2 frame, libvpx-vp9 profile 1, yuv444p.
    let s = open(include_bytes!("vp9-p1.ivf").as_slice());
    let id = FrameId(0);
    assert!(!c.supports_thumbnail(&s, id));
    let DecodeState::Undecodable { missing_prereq, .. } = c.decode_frame(&s, id) else {
        panic!("unsupported chroma")
    };
    assert!(missing_prereq.to_string().contains("profile 0 or 2"));
    let unit = s.frames[0].sub_units[0];
    let lineage = s.resolve_lineage(EntityAnchor::SubUnit(unit));
    let v = inspect_lineage_node(&s, lineage.active_node().unwrap()).unwrap();
    assert!(v.error_message.is_none());
    assert!(!v.tree.nodes.is_empty());
    assert_eq!(
        s.source
            .slice(s.sub_unit(unit).unwrap().byte_range.clone())
            .unwrap(),
        &include_bytes!("vp9-p1.ivf")[44..]
    );
    let inspect = playback().unit_inspector(&s, unit).unwrap();
    let view = inspect(&s, s.sub_unit(unit).unwrap(), None, &mut || false).unwrap();
    assert!(view.error_message.is_none(), "{:?}", view.error_message);
    assert!(
        view.tree
            .find_by_path("compressed_header.symbols")
            .is_some()
    );
    let mut bytes = REFS[..32].to_vec();
    bytes[24..28].copy_from_slice(&1u32.to_le_bytes());
    bytes.extend_from_slice(&1u32.to_le_bytes());
    bytes.extend_from_slice(&0u64.to_le_bytes());
    bytes.push(0x8a);
    let s = open(bytes);
    let DecodeState::Undecodable { missing_prereq, .. } = c.decode_frame(&s, id) else {
        panic!("empty slot")
    };
    assert_eq!(
        yams_diagnostics::DiagnosticReport::capture(&missing_prereq).code(),
        "video.missing_dependency"
    );
    assert!(!c.supports_thumbnail(&s, id));
}

#[test]
fn wire_inspection_selects_superframe_members_and_the_redisplay_instruction() {
    let s = open(REFS);
    for i in [1, 4] {
        for a in s.presentation().actions_for_record(FrameId(i)) {
            let unit = s.sub_unit(a.units[0]).unwrap();
            let inspect = playback().unit_inspector(&s, unit.id).unwrap();
            let v = inspect(&s, unit, None, &mut || false).unwrap();
            assert!(v.error_message.is_none(), "{:?}", v.error_message);
            assert_eq!(
                &v.raw_bytes[..],
                s.source.slice(unit.byte_range.clone()).unwrap()
            );
            if i == 4 {
                assert!(v.tree.find_by_path("frame_to_show_map_idx").is_some());
                assert!(v.tree.find_by_path("compressed_header").is_none());
            } else {
                let show = v.tree.find_by_path("show_frame").unwrap();
                assert_eq!(
                    show.value,
                    wire_codec::SyntaxValue::Bool(a.display.is_some())
                );
                assert!(v.tree.find_by_path("compressed_header.symbols").is_some());
            }
        }
    }
}
