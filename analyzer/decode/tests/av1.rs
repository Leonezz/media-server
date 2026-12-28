// Testsrc2 at 24 fps, aomenc --ivf --passes=1 --cq-level=32 --end-usage=q
// --cpu-used=3 --threads=1 --row-mt=0. Lag 0 except -ref (18 with ALTREF).
// -sr uses denominators 12. -grain uses --film-grain-test=1. Compare
// FFmpeg/libdav1d -fps_mode passthrough with aomdec --rawvideo at native depth.
// -grain-ref was also decoded with dav1d --filmgrain 0.
use analyzer_core::{
    AnalysisSession, FrameId, SubUnitId,
    presentation::{ActionKind, PictureId},
};
use analyzer_decode::{DecodeState, DecodedVideoFrame, VideoDecoder, playback};
use analyzer_inputs::Inputs;
use analyzer_playback::{
    PlaneLayout,
    frame::YuvMatrix,
    model::BlockRect,
    reconstruction::{Component, ResidualSource, TransformKind},
    regions::{EvidenceError, SampleEvidence},
};
use tokio_util::bytes::Bytes;

const VIDEO: &[u8] = include_bytes!("av1.ivf");
const PLANES: &[u8] = include_bytes!("av1.yuv");
const REFS: &[u8] = include_bytes!("av1-ref.ivf");
const REF_PLANES: &[u8] = include_bytes!("av1-ref.yuv");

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
        (frame.width(), frame.height(), frame.source_bit_depth()),
        (width, height, depth)
    );
    assert_eq!(frame.layout(), PlaneLayout::Yuv420);
    let n = (width * height) as usize;
    let step = if depth == 8 { 1 } else { 2 };
    let mut expected = bytes[index * n * 3 / 2 * step..][..n * 3 / 2 * step]
        .chunks_exact(step)
        .map(|pair| {
            if step == 1 {
                u16::from(pair[0])
            } else {
                u16::from_le_bytes([pair[0], pair[1]])
            }
        });
    let mut last = [0; 3];
    for (c, size) in Component::ALL.into_iter().zip([n, n / 4, n / 4]) {
        let mut samples = frame.planes.samples(c);
        assert_eq!(samples.len(), size);
        last[c as usize] = samples.next_back().unwrap();
        assert!(
            samples
                .chain([last[c as usize]])
                .eq(expected.by_ref().take(size)),
            "frame {index}, depth {depth}, {c:?}"
        );
    }
    assert_eq!(frame.yuv_at(width - 1, height - 1), Some(last));
}
#[test]
fn previews_and_thumbnails_match_all_displays_after_random_access() {
    let mut c = playback().video();
    for (data, bytes, w, h, depth, count) in [
        (VIDEO, PLANES, 66, 50, 8, 7),
        (
            include_bytes!("av1-10.ivf"),
            include_bytes!("av1-10.yuv"),
            80,
            64,
            10,
            4,
        ),
        (
            include_bytes!("av1-sr.ivf"),
            include_bytes!("av1-sr.yuv"),
            128,
            96,
            8,
            3,
        ),
        (
            include_bytes!("av1-grain.ivf"),
            include_bytes!("av1-grain.yuv"),
            96,
            80,
            8,
            3,
        ),
        (REFS, REF_PLANES, 128, 96, 8, 18),
    ] {
        let s = open(data);
        assert_eq!(s.frames.len(), count);
        for i in (0..count).chain([0, count - 1, 2, 1]) {
            let id = FrameId(i as u32);
            let preview = ready(c.decode_frame(&s, id));
            check(&preview, i, bytes, w, h, depth);
            assert_eq!(preview.pts_ms, s.frame(id).unwrap().pts_ms);
            assert!(c.supports_thumbnail(&s, id));
            let thumb = ready(c.decode_thumbnail(&s, id, || false));
            check(&thumb, i, bytes, w, h, depth);
            assert!(thumb.blocks.is_none());
        }
    }
}

#[test]
fn hidden_update_is_not_displayed_until_requested() {
    let mut c = playback().video();
    let s = open(REFS);
    let graph = s.presentation();
    let actions: Vec<_> = graph.actions_for_record(FrameId(1)).collect();
    let hidden = actions
        .iter()
        .find(|a| a.display.is_none() && matches!(a.kind, ActionKind::Reconstruct(_)))
        .unwrap();
    assert!(actions.iter().any(|a| a.display.is_some()));
    assert!(matches!(
        c.decode_selection(&s, FrameId(1), Some(hidden.id), || false),
        DecodeState::Undecodable { .. }
    ));
    let f = ready(c.decode_frame(&s, FrameId(1)));
    check(&f, 1, REF_PLANES, 128, 96, 8);
    let uses = c.scan_pictures(&s, FrameId(1), || false).unwrap().unwrap();
    assert_eq!(uses.len(), 5);
    assert_eq!(
        uses[4].references,
        [PictureId(0), PictureId(1), PictureId(3), PictureId(4)]
    );
    let (analysis, blocked) = c.decode_for_scan(&s, FrameId(1), || false);
    assert!(blocked.is_none());
    let frame = ready(analysis);
    let probe = frame.blocks.as_ref().unwrap().regions().unwrap();
    assert!(probe.details((81, 66)).is_some());
    assert_eq!(probe.origin((0, 0).into()).unwrap().bits, 175..192);
    assert_eq!(
        probe.sample((81, 66), Component::Y).unwrap_err(),
        analyzer_playback::regions::EvidenceError::NotCaptured
    );
    let trigger = graph.actions_for_record(FrameId(2)).next().unwrap();
    assert!(matches!(trigger.kind, ActionKind::ShowExisting { .. }));
    let f = ready(c.decode_frame(&s, FrameId(2)));
    check(&f, 2, REF_PLANES, 128, 96, 8);
    assert_eq!(f.pts_ms, s.frame(FrameId(2)).unwrap().pts_ms);
}

fn final_sample(trace: &SampleEvidence) -> u16 {
    if let Some((n, stage)) = trace.stages.iter().enumerate().next_back() {
        stage.values[trace.stage_grid(n).1]
    } else {
        trace.block.pre_filter[trace.selected]
    }
}

fn sample(data: &[u8], index: usize, depth: u8) -> u16 {
    if depth == 8 {
        data[index].into()
    } else {
        u16::from_le_bytes(data[2 * index..2 * index + 2].try_into().unwrap())
    }
}

fn native(data: &'static [u8], planes: &[u8], frames: std::ops::Range<u32>) {
    let s = open(data);
    let mut c = playback().video();
    let filter_oracle = data == REFS;
    let mut count = 0;
    let mut rectangular = 0;

    for i in frames {
        let frame = ready(c.decode_frame(&s, FrameId(i)));
        let map = frame.blocks.as_ref().unwrap();
        let probe = map.regions().unwrap();
        let n = (frame.width() * frame.height()) as usize;
        let depth = frame.source_bit_depth();
        for component in Component::ALL {
            let step = if component == Component::Y { 1 } else { 2 };
            let offset = match component {
                Component::Y => 0,
                Component::Cb => n,
                Component::Cr => n + n / 4,
            };
            for y in 0..frame.height() / step {
                for x in 0..frame.width() / step {
                    let point = (x * step, y * step);
                    let tr = probe.sample(point, component).unwrap_or_else(|e| {
                        panic!(
                            "#{i} {component:?} {point:?} {e:?} {:?}",
                            probe.details(point)
                        )
                    });
                    assert!(
                        tr.input_error.is_none() && !tr.inputs.is_empty(),
                        "#{i} {component:?} {point:?} {:?}",
                        tr.fields
                    );
                    let b = &tr.block;
                    let r = b.rect;
                    let j = tr.selected;
                    let raw =
                        i as usize * n * 3 / 2 + offset + (y * (frame.width() / step) + x) as usize;
                    assert_eq!(b.rect.y + j as u32 / r.width, y);
                    assert_eq!(
                        (i32::from(b.predictor[j]) + b.residual[j]).clamp(0, (1 << depth) - 1),
                        i32::from(b.pre_filter[j])
                    );
                    if let Some(scale) = &tr.resampling {
                        assert!(scale.columns[j % r.width as usize].contains(&x));
                        assert_eq!(scale.reads.len(), 8);
                    } else {
                        assert_eq!(b.rect.x + j as u32 % r.width, x);
                    }
                    assert_eq!(
                        final_sample(&tr),
                        sample(planes, raw, depth),
                        "#{i} {component:?} {point:?}"
                    );
                    if let ResidualSource::Coded(tx) = &b.source {
                        assert_eq!(tx.levels.len(), (r.width * r.height) as usize);
                        assert_eq!(tx.levels.len(), tx.dequantized.as_ref().unwrap().len());
                        rectangular += usize::from(r.width != r.height);
                    }
                    if filter_oracle && i == 0 {
                        assert_eq!(
                            b.pre_filter[j],
                            u16::from(include_bytes!("av1-before.yuv")[raw])
                        );
                        for (pos, stage) in tr.stages.iter().enumerate() {
                            let expected = match stage.name {
                                "Deblock" => include_bytes!("av1-deblock.yuv")[raw],
                                "CDEF" => include_bytes!("av1-cdef.yuv")[raw],
                                "Loop restoration" => REF_PLANES[raw],
                                _ => panic!("unexpected {}", stage.name),
                            };
                            assert_eq!(
                                stage.values[tr.stage_grid(pos).1],
                                u16::from(expected),
                                "{} #{i} {component:?} {point:?}",
                                stage.name
                            );
                        }
                    }
                    if let Some(mapping) = &tr.resampling
                        && i == 0
                    {
                        let stage = mapping.first_stage;
                        assert_eq!(
                            tr.stages[stage].values[tr.stage_grid(stage).1],
                            u16::from(include_bytes!("av1-upscaled.yuv")[raw])
                        );
                    }
                    if let Some(grain) = tr
                        .stages
                        .iter()
                        .position(|st| st.name.starts_with("Film grain"))
                    {
                        let ungrained = if grain == 0 {
                            b.pre_filter[j]
                        } else {
                            tr.stages[grain - 1].values[tr.stage_grid(grain - 1).1]
                        };
                        assert_eq!(
                            ungrained,
                            u16::from(include_bytes!("av1-grain-ref.yuv")[raw])
                        );
                    }
                    count += 1;
                }
            }
        }
    }
    assert!(count > 0 && rectangular > 0);
}

#[test]
fn native_samples_reconcile_at_eight_and_ten_bits() {
    native(VIDEO, PLANES, 0..7);
    native(
        include_bytes!("av1-10.ivf"),
        include_bytes!("av1-10.yuv"),
        0..4,
    );
}

#[test]
fn native_samples_reconcile_before_and_after_resampling_and_display_grain() {
    native(
        include_bytes!("av1-grain.ivf"),
        include_bytes!("av1-grain.yuv"),
        0..3,
    );
    native(
        include_bytes!("av1-sr.ivf"),
        include_bytes!("av1-sr.yuv"),
        0..3,
    );
}

#[test]
fn native_samples_reconcile_on_hidden_updates_and_redisplay() {
    native(REFS, REF_PLANES, 0..9);
}
#[test]
fn native_samples_reconcile_on_the_second_half_of_the_prediction_chain() {
    native(REFS, REF_PLANES, 9..18);
}

// Wrap controlled action sequences without changing the bytes inside any OBU.
fn ivf(payloads: &[&[u8]]) -> AnalysisSession {
    let mut stream = VIDEO[..32].to_vec();
    stream[24..28].copy_from_slice(&(payloads.len() as u32).to_le_bytes());
    for (i, raw) in payloads.iter().enumerate() {
        stream.extend_from_slice(&(raw.len() as u32).to_le_bytes());
        stream.extend_from_slice(&(i as u64).to_le_bytes());
        stream.extend_from_slice(raw);
    }
    open(stream)
}

#[test]
fn fresh_sequences_do_not_inherit_old_slots_or_bit_depth() {
    let source = open(VIDEO);
    let ten = include_bytes!("av1-10.ivf");
    let next = open(ten.as_slice());
    let a = |i: usize| &VIDEO[source.frames[i].payload_range.clone()];
    let b = |i: usize| &ten[next.frames[i].payload_range.clone()];
    let s = ivf(&[a(0), a(1), b(0), b(1), a(0), a(1)]);
    let mut c = playback().video();
    for i in [0, 1, 2, 3, 4, 5, 3, 1] {
        let id = FrameId(i);
        let f = ready(c.decode_frame(&s, id));
        assert!(c.supports_thumbnail(&s, id));
        if i == 2 || i == 3 {
            check(
                &f,
                (i % 2) as usize,
                include_bytes!("av1-10.yuv"),
                80,
                64,
                10,
            );
        } else {
            check(&f, (i % 2) as usize, PLANES, 66, 50, 8);
        }
    }
    let invalid = [&b(0)[..14], &a(1)[2..]].concat();
    let broken = ivf(&[a(0), &invalid, b(0)]);
    ready(c.decode_frame(&broken, FrameId(0)));
    assert!(!c.supports_thumbnail(&broken, FrameId(1)));
    assert!(matches!(
        c.decode_frame(&broken, FrameId(1)),
        DecodeState::Undecodable { .. }
    ));
    check(
        &ready(c.decode_frame(&broken, FrameId(2))),
        0,
        include_bytes!("av1-10.yuv"),
        80,
        64,
        10,
    );
}

#[test]
fn separate_tile_groups_link_to_their_own_bytes_in_ivf_and_raw_obu() {
    // aomenc --tile-columns=1 --num-tile-groups=2 --sb-size=64
    let data = include_bytes!("av1-tiles.ivf");
    let planes = include_bytes!("av1-tiles.yuv");
    let wrapped = open(data.as_slice());
    let raw = wrapped
        .frames
        .iter()
        .flat_map(|f| data[f.payload_range.clone()].iter().copied())
        .collect::<Vec<_>>();
    let elementary = Inputs::from_bytes("test.obu", raw.into(), None).unwrap();
    let mut c = playback().video();
    for s in [&wrapped, &elementary] {
        let graph = s.presentation();
        assert_eq!(graph.displays().len(), 2);
        for i in [1, 0, 1] {
            let a = graph.action(graph.displays()[i].trigger).unwrap();
            assert_eq!(a.units.len(), 3);
            assert!(c.supports_thumbnail(s, a.record));
            let f = ready(c.decode_frame(s, a.record));
            check(&f, i, planes, 192, 64, 8);
            let map = f.blocks.as_ref().unwrap();
            for (x, n) in [(0, 1), (127, 1), (128, 2), (191, 2)] {
                let u = map.region_at(x, 32).unwrap().unit.unwrap();
                assert_eq!(u, a.units[n]);
                let origin = map.regions().unwrap().origin((x, 32).into()).unwrap();
                assert_eq!(origin.resolve(s).unwrap().id, u);
                assert_eq!(graph.action_for_unit(u).unwrap().id, a.id);
                let raw = s
                    .source
                    .slice(s.sub_unit(u).unwrap().byte_range.clone())
                    .unwrap();
                assert_eq!(raw[0] >> 3, 4);
            }
        }
    }
}

#[test]
fn replay_limit_counts_later_tile_owners_but_stops_at_the_requested_unit() {
    use analyzer_decode::MAX_ANALYSIS_RECORDS;
    let data = include_bytes!("av1-tiles.ivf");
    let mut redundant = data[58..72].to_vec();
    redundant[0] = 0x3a;
    let padding = [0x7a, 1, 0];
    // The frame header and both tile groups belong to one action but
    // occupy three records. Only the header is the restart point.
    for middle in [redundant.as_slice(), &padding] {
        for count in [MAX_ANALYSIS_RECORDS, MAX_ANALYSIS_RECORDS + 1] {
            let raw = [
                &data[44..1006],
                &middle.repeat(count - 3),
                &data[1006..1531],
            ]
            .concat();
            let s = Inputs::from_bytes("tiles.obu", raw.into(), None).unwrap();
            let graph = s.presentation();
            let action = graph.action(graph.displays()[0].trigger).unwrap();
            let record = action.record;
            let last = *action.units.last().unwrap();
            assert_eq!(
                s.sub_unit(last).unwrap().frame_id.0 - record.0 + 1,
                count as u32
            );
            assert_eq!(s.nearest_restart_before(record), Some(record));
            let inspect = |id| {
                let unit = s.sub_unit(id).unwrap();
                let reader = playback().unit_inspector(&s, id).unwrap();
                reader(&s, unit, None, &mut || false)
            };
            for &early in &action.units[..2] {
                assert_eq!(inspect(early).unwrap().error_message, None);
            }
            let mut cursor = playback().video();
            let uses = cursor.scan_pictures(&s, record, || false).unwrap();
            let (state, blocked) = cursor.decode_for_scan(&s, record, || false);
            assert!(blocked.is_none());
            if count == MAX_ANALYSIS_RECORDS {
                let view = inspect(last).unwrap();
                assert_eq!(view.error_message, None);
                assert!(
                    view.tree
                        .find_by_path("tile[1].tile_data.symbols")
                        .is_some()
                );
                assert_eq!(uses.unwrap().len(), 1);
                ready(state);
            } else {
                let DecodeState::Undecodable { missing_prereq, .. } = state else {
                    panic!("the last group is beyond the analysis window");
                };
                for error in [
                    inspect(last).unwrap_err(),
                    uses.unwrap_err(),
                    missing_prereq,
                ] {
                    assert_eq!(error.stage(), "picture.seek");
                    assert!(error.is_replay_limit());
                    assert_eq!(error.summary(), "Picture analysis replay limit exceeded");
                }
            }
            let preview = ready(cursor.decode_frame(&s, record));
            check(&preview, 0, include_bytes!("av1-tiles.yuv"), 192, 64, 8);
        }
    }
}

#[test]
fn independent_displays_in_one_record_stop_at_the_requested_trigger() {
    let s = open(REFS);
    let raw = |i: usize| &REFS[s.frames[i].payload_range.clone()];
    let pair = [raw(1), raw(2)].concat();
    let merged = ivf(&[raw(0), &pair, raw(3)]);
    let id = FrameId(1);
    let actions = merged
        .presentation()
        .displays_for_record(id)
        .map(|d| d.trigger)
        .collect::<Vec<_>>();
    assert_eq!(actions.len(), 2);
    let mut c = playback().video();
    for (action, i) in [
        (Some(actions[0]), 1),
        (Some(actions[1]), 2),
        (None, 2),
        (Some(actions[0]), 1),
    ] {
        let f = ready(c.decode_selection(&merged, id, action, || false));
        check(&f, i, REF_PLANES, 128, 96, 8);
        let map = f.blocks.as_ref().unwrap().regions().unwrap();
        let point = (81, 66);
        let sample =
            map.sample_replay().unwrap()(&merged, id, &f, point, Component::Y, &mut || false)
                .unwrap();
        assert_eq!(sample, map.sample(point, Component::Y).unwrap());
        check(
            &ready(c.decode_frame(&merged, FrameId(2))),
            3,
            REF_PLANES,
            128,
            96,
            8,
        );
    }
}

#[test]
fn cancellation_and_damage_discard_advanced_state_and_recover_at_a_key() {
    let s = open(VIDEO);
    let mut c = playback().video();
    let mut polls = 0;
    let state = c.decode_cancellable(&s, FrameId(3), || {
        polls += 1;
        polls >= 10
    });
    assert!(matches!(state, DecodeState::Undecodable { .. }));
    check(&ready(c.decode_frame(&s, FrameId(3))), 3, PLANES, 66, 50, 8);
    let mut corrupt = VIDEO.to_vec();
    let r = s.frames[1].payload_range.clone();
    corrupt[r.end - 1] = 0;
    let damaged = open(corrupt);
    for i in [1, 2, 3] {
        assert!(matches!(
            c.decode_frame(&damaged, FrameId(i)),
            DecodeState::Undecodable { .. }
        ));
    }
    check(
        &ready(c.decode_frame(&damaged, FrameId(5))),
        5,
        PLANES,
        66,
        50,
        8,
    );
}

// FNV-1a of the displayed planes from dav1d, after shifting to 8-bit
// precision. Check each plane independently to catch UV order and stride.
fn check_preview(frame: &DecodedVideoFrame, layout: PlaneLayout, expected: [u64; 3]) {
    assert_eq!(frame.layout(), layout);
    for component in Component::ALL {
        let plane = frame.planes.samples(component);
        let (width, height) = layout
            .dimensions(component, (frame.width(), frame.height()))
            .unwrap();
        assert_eq!(plane.len(), (width * height) as usize);
        let hash = plane.fold(0xcbf29ce484222325u64, |hash, sample| {
            let byte = sample >> (frame.source_bit_depth() - 8);
            (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
        });
        assert_eq!(hash, expected[component as usize], "{component:?}");
    }
}

#[test]
fn high_444_preserves_native_coordinates_and_wire_positions() {
    use analyzer_core::EntityAnchor;
    use analyzer_inputs::inspect_lineage_node;
    // A 34×26 high-profile 4:4:4 frame from aomenc.
    let s = open(include_bytes!("av1-high.ivf").as_slice());
    let id = FrameId(0);
    let mut c = playback().video();
    assert!(c.supports_thumbnail(&s, id));
    let frame = ready(c.decode_frame(&s, id));
    let thumb = ready(c.decode_thumbnail(&s, id, || false));
    for display in [&frame, &thumb] {
        assert_eq!(
            (
                display.width(),
                display.height(),
                display.source_bit_depth()
            ),
            (34, 26, 8)
        );
        check_preview(
            display,
            PlaneLayout::Yuv444,
            [0xcd7612150ce82073, 0xf8e66572295b4fd9, 0x24023cab95fd4110],
        );
    }
    let probe = frame.blocks.as_ref().unwrap().regions().unwrap();
    assert_eq!(probe.plane_layout(), PlaneLayout::Yuv444);
    for (component, expected) in Component::ALL.into_iter().zip([54, 137, 100]) {
        let trace = probe.sample((33, 25), component).unwrap();
        let r = trace.block.rect;
        let i = trace.selected as u32;
        assert_eq!((r.x + i % r.width, r.y + i / r.width), (33, 25));
        assert_eq!(final_sample(&trace), expected);
    }
    let unit = s.frames[0].sub_units[1];
    let lineage = s.resolve_lineage(EntityAnchor::SubUnit(unit));
    let v = inspect_lineage_node(&s, lineage.active_node().unwrap()).unwrap();
    assert!(v.error_message.is_none());
    assert!(!v.tree.nodes.is_empty());
    assert_eq!(
        s.source
            .slice(s.sub_unit(unit).unwrap().byte_range.clone())
            .unwrap(),
        &include_bytes!("av1-high.ivf")[46..58]
    );
    // Entropy inspection keeps the packet’s original byte coordinates.
    let coded = *s.frames[0].sub_units.last().unwrap();
    let inspect = playback().unit_inspector(&s, coded).unwrap();
    let unit = s.sub_unit(coded).unwrap();
    let first = inspect(&s, unit, None, &mut || false).unwrap();
    assert_eq!(first.error_message, None);
    assert!(
        first
            .tree
            .find_by_path("tile[0].tile_data.symbols")
            .is_some()
    );

    // This packet ends in 0x90. Its last set bit is the arithmetic stop
    // bit, which can live beyond the first page of coded blocks.
    let focus = wire_codec::InspectFocus::Byte(unit.byte_range.len() - 1);
    let view = inspect(&s, unit, Some(focus), &mut || false).unwrap();
    assert_eq!(view.error_message, None);
    assert_eq!(view.raw_bytes, first.raw_bytes);
    let bit = view
        .tree
        .find_by_path("tile[0].tile_data.symbols.trailing_one_bit")
        .unwrap();
    assert_eq!(bit.span.start, wire_codec::BitPos::new(539, 3));
    assert_eq!(
        view.tree.node_at_bit(bit.span.start),
        wire_codec::BitHit::Node(bit.id)
    );
}

// aomenc, 16×16 4:4:4, color primaries / transfer / matrix = 1/13/0.
const IDENTITY: &[u8] = &[
    0x12, 0, 0x0a, 0x0c, 0x20, 0, 0, 1, 0x9f, 0xf9, 0xb5, 0xf3, 0x40, 0x43, 0x40, 8, 0x32, 0x16,
    0x10, 0, 0x8c, 0, 0, 2, 0, 0, 0, 0, 0x57, 0xb6, 0xd8, 0xb5, 0xec, 0x3c, 0x52, 0x0b, 0x35, 0x80,
    0x21, 0xb0,
];

#[test]
fn native_monochrome_and_identity_keep_their_actual_planes_across_configuration_changes() {
    // aomenc --monochrome, 16×16 gray10le. A second key uses 12-bit profile 2.
    let main = &[
        0x12, 0, 0x0a, 9, 0, 0, 0, 1, 0x9f, 0xf9, 0xb5, 0xf3, 0xc4, 0x32, 0x0d, 0x10, 0, 0x90,
        0x80, 0, 8, 0, 0, 1, 0x10, 0xd3, 0x83, 0xd0,
    ];
    let professional = &[
        0x12, 0, 0x0a, 9, 0x40, 0, 0, 1, 0x9f, 0xf9, 0xb5, 0xf3, 0xe2, 0x32, 0x0d, 0x10, 0, 0x91,
        0, 0, 8, 0, 0, 1, 0x10, 0xd3, 0x85, 0x10,
    ];
    let s = ivf(&[main, IDENTITY, professional]);
    let mut c = playback().video();
    for (index, depth, value) in [(0, 10, 324), (2, 12, 1301), (0, 10, 324)] {
        let id = FrameId(index);
        assert!(c.supports_thumbnail(&s, id));
        let frame = ready(c.decode_frame(&s, id));
        assert_eq!(frame.layout(), PlaneLayout::Monochrome);
        assert_eq!(frame.source_bit_depth(), depth);
        assert!(frame.planes.samples(Component::Y).eq([value; 16 * 16]));
        assert!(
            frame.planes.samples(Component::Cb).len() == 0
                && frame.planes.samples(Component::Cr).len() == 0
        );
        assert_eq!(frame.component_at(Component::Cb, 15, 15), None);
        let probe = frame.blocks.as_ref().unwrap().regions().unwrap();
        assert_eq!(probe.plane_layout(), PlaneLayout::Monochrome);
        assert_eq!(
            final_sample(&probe.sample((15, 15), Component::Y).unwrap()),
            value
        );
        for plane in [Component::Cb, Component::Cr] {
            assert_eq!(
                probe.sample((15, 15), plane).unwrap_err(),
                EvidenceError::OutsidePicture
            );
        }
    }
    let rgb = ready(c.decode_frame(&s, FrameId(1)));
    assert_eq!(
        (rgb.layout(), rgb.matrix()),
        (PlaneLayout::Yuv444, YuvMatrix::Identity)
    );
    assert_eq!(rgb.yuv_at(15, 15), Some([81, 90, 240]));
    let pixel = rgb.probe_pixel(15, 15).unwrap();
    assert_eq!((pixel.r, pixel.g, pixel.b), (240, 81, 90));
}

#[test]
fn professional_422_preserves_vertical_coordinates_through_cfl_superres_and_motion() {
    use analyzer_playback::dependencies::ReadRole;
    let obus = include_bytes!("../../../codec/av1/tests/data/422-filters-10.obu");
    let s = ivf(&[&obus[..919], &obus[919..1037]]);
    let mut c = playback().video();
    let frame = ready(c.decode_frame(&s, FrameId(0)));
    assert_eq!(
        (frame.width(), frame.height(), frame.source_bit_depth()),
        (160, 144, 10)
    );
    check_preview(
        &frame,
        PlaneLayout::Yuv422,
        [0x6f3cc3ecea96b032, 0x63ccaa7b1a1afdb2, 0xefd3ee64f093db43],
    );
    let probe = frame.blocks.as_ref().unwrap().regions().unwrap();
    assert_eq!(probe.plane_layout(), PlaneLayout::Yuv422);
    let cfl = probe.sample((40, 128), Component::Cb).unwrap();
    assert_eq!(final_sample(&cfl), 172);
    let center = cfl
        .inputs
        .iter()
        .find(|input| input.component == Component::Y)
        .unwrap()
        .reads
        .iter()
        .filter(|read| read.role == ReadRole::Center)
        .map(|read| read.at)
        .collect::<Vec<_>>();
    assert_eq!(center, [(32, 128), (33, 128)]);
    let edge = probe.sample((159, 143), Component::Cb).unwrap();
    assert_eq!(final_sample(&edge), 401);
    let scale = edge.resampling.as_ref().unwrap();
    assert_eq!(scale.reads.len(), 8);
    assert!(
        scale
            .reads
            .iter()
            .all(|read| read.at.0 < 64 && read.at.1 == 143)
    );
    let r = scale.rect;
    let i = scale.selected as u32;
    assert_eq!((r.x + i % r.width, r.y + i / r.width), (79, 143));
    assert!(
        edge.stages
            .iter()
            .any(|stage| stage.name == "Loop restoration")
    );
    let inter = ready(c.decode_frame(&s, FrameId(1)));
    let probe = inter.blocks.as_ref().unwrap().regions().unwrap();
    for (component, denominator) in [(Component::Y, 8), (Component::Cb, 16)] {
        let trace = probe.sample((40, 128), component).unwrap();
        let mv = trace.inputs[0].motion.unwrap();
        assert_eq!((mv.delta, mv.denominator.get()), ([6, 0], denominator));
    }
}

#[test]
fn grain_is_measured_on_the_actual_display_plane() {
    for (key, layout, values) in [
        (
            &include_bytes!("../../../codec/av1/tests/data/422-grain-8.obu")[..174],
            PlaneLayout::Yuv422,
            [80, 91, 240],
        ),
        (
            &include_bytes!("../../../codec/av1/tests/data/444-grain-10.obu")[..168],
            PlaneLayout::Yuv444,
            [320, 364, 956],
        ),
    ] {
        let s = ivf(&[key]);
        let frame = ready(playback().video().decode_frame(&s, FrameId(0)));
        assert_eq!(frame.layout(), layout);
        let probe = frame.blocks.as_ref().unwrap().regions().unwrap();
        for (component, expected) in Component::ALL.into_iter().zip(values) {
            let trace = probe.sample((67, 49), component).unwrap();
            assert_eq!(
                trace.stages.last().unwrap().name,
                "Film grain · display only"
            );
            assert_eq!(final_sample(&trace), expected);
            assert_eq!(frame.component_at(component, 67, 49), Some(expected));
        }
    }
}

#[test]
fn unsupported_sampling_remains_inspectable_and_missing_slots_have_no_preview() {
    // Change just the sequence to Main, adding mono_chrome=0. CICP 1/13/0
    // still implies 4:4:4, which is forbidden for that profile (§6.4.1).
    let mut bytes = IDENTITY.to_vec();
    bytes[4] = 0;
    bytes[12..16].copy_from_slice(&[0x20, 0x21, 0xa0, 4]);
    let s = ivf(&[&bytes]);
    let id = FrameId(0);
    let mut c = playback().video();
    assert!(!c.supports_thumbnail(&s, id));
    let DecodeState::Undecodable { missing_prereq, .. } = c.decode_frame(&s, id) else {
        panic!("unsupported profile");
    };
    assert!(
        missing_prereq.to_string().contains("Unsupported AV1"),
        "{missing_prereq}"
    );
    let coded = *s.frames[0].sub_units.last().unwrap();
    let inspect = playback().unit_inspector(&s, coded).unwrap();
    let view = inspect(&s, s.sub_unit(coded).unwrap(), None, &mut || false).unwrap();
    assert_eq!(view.error_message, None);
    assert!(
        view.tree
            .find_by_path("tile[0].tile_data.symbols")
            .is_some()
    );

    let empty = ivf(&[&[0x12, 0, 0x1a, 1, 0xc8]]);
    assert!(!c.supports_thumbnail(&empty, id));
    assert!(matches!(
        c.decode_frame(&empty, id),
        DecodeState::Undecodable { .. }
    ));
}

#[test]
fn a_chroma_point_uses_the_reconstructed_luma_plane_and_its_own_dc_neighbors() {
    use analyzer_playback::dependencies::ReadRole;
    let s = open(REFS);
    let f = ready(playback().video().decode_frame(&s, FrameId(0)));
    let map = f.blocks.as_ref().unwrap();
    let probe = map.regions().unwrap();
    assert_eq!(probe.details((49, 2)).unwrap().mode, "Palette");
    let trace = probe.sample((49, 2), Component::Cb).unwrap();
    let b = &trace.block;
    assert_eq!(
        b.rect,
        BlockRect {
            x: 24,
            y: 0,
            width: 8,
            height: 8
        }
    );
    let [dc, y] = trace.inputs.as_slice() else {
        panic!("missing CfL sources");
    };
    assert_eq!((dc.component, y.component), (Component::Cb, Component::Y));
    assert_eq!(dc.reads.len(), 8);
    assert_eq!(dc.reads[0].at, (23, 0));
    assert_eq!(dc.reads[0].value, 16);
    assert_eq!(y.reads.len(), 256);
    let before = include_bytes!("av1-before.yuv");
    for read in &y.reads {
        let (x, y) = read.at;
        assert_eq!(read.value, u16::from(before[(y * 128 + x) as usize]));
    }
    let center: Vec<_> = y
        .reads
        .iter()
        .filter(|v| v.role == ReadRole::Center)
        .map(|v| v.at)
        .collect();
    assert_eq!(center, [(48, 2), (49, 2), (48, 3), (49, 3)]);
    let j = trace.selected;
    assert_eq!(
        (
            b.predictor[j],
            b.residual[j],
            b.pre_filter[j],
            final_sample(&trace)
        ),
        (108, -7, 101, 100)
    );

    let tr = probe.sample((89, 62), Component::Y).unwrap();
    assert_eq!(
        tr.block.rect,
        BlockRect {
            x: 88,
            y: 60,
            width: 4,
            height: 4
        }
    );
    assert_eq!(tr.inputs[0].reads.len(), 8);
    let ResidualSource::Coded(tx) = &tr.block.source else {
        panic!("missing levels");
    };
    assert_eq!(tx.kind, TransformKind::Named("DCT_ADST"));
    assert_eq!(
        (tx.levels[0], tx.dequantized.as_ref().unwrap()[0]),
        (4, 420)
    );
    assert_eq!(tr.block.predictor[tr.selected], 119);
    assert_eq!(tr.block.residual[tr.selected], -4);
}

#[test]
fn hidden_sources_blend_in_fixed_point_before_residual_and_cdef() {
    let s = open(REFS);
    let mut c = playback().video();
    let f = ready(c.decode_frame(&s, FrameId(1)));
    let map = f.blocks.as_ref().unwrap();
    let probe = map.regions().unwrap();
    let point = (81, 66);
    let rect = BlockRect {
        x: 80,
        y: 64,
        width: 16,
        height: 16,
    };
    assert_eq!(map.region_at(point.0, point.1).unwrap().rect, rect);
    let detail = probe.details(point).unwrap();
    assert_eq!(detail.picture, PictureId(5));
    let used = detail
        .slots
        .iter()
        .enumerate()
        .filter_map(|(i, s)| s.motion.map(|_| i))
        .collect::<Vec<_>>();
    assert_eq!(used, [0, 4]);
    let tr = probe.sample(point, Component::Y).unwrap();
    assert_eq!(tr.block.rect, rect);
    let [a, b] = tr.inputs.as_slice() else {
        panic!("missing sources");
    };
    assert_eq!(
        (a.picture, b.picture),
        (Some(PictureId(0)), Some(PictureId(4)))
    );
    assert_eq!((a.reads[0].at, b.reads[0].at), (point, point));
    assert_eq!((a.reads[0].value, b.reads[0].value), (62, 82));
    let i = tr.selected;
    assert_eq!(b.source_patch.as_ref().unwrap()[i], 82);
    assert_eq!(
        (
            tr.block.predictor[i],
            tr.block.residual[i],
            tr.block.pre_filter[i]
        ),
        (72, 43, 115)
    );
    assert_eq!(
        tr.stages
            .iter()
            .map(|st| (st.name, st.values[i]))
            .collect::<Vec<_>>(),
        [("Deblock", 115), ("CDEF", 114)]
    );
    let sub = probe.sample((85, 10), Component::Y).unwrap();
    let input = &sub.inputs[0];
    let mv = input.motion.unwrap();
    assert_eq!((mv.delta, mv.denominator.get()), ([-2, -13], 8));
    assert_eq!(input.reads.len(), 16);
    assert_eq!((input.reads[0].at, input.reads[0].value), ((83, 7), 23));
    assert_eq!(input.picture, Some(PictureId(3)));
    assert_eq!(sub.block.predictor[sub.selected], 168);
    // The eighth trigger shows P2, not the last reconstruction in its record.
    let redisplayed = ready(c.decode_frame(&s, FrameId(8)));
    let map = redisplayed.blocks.as_ref().unwrap();
    let p = map.regions().unwrap();
    let d = p.details((121, 66)).unwrap();
    assert_eq!(d.picture, PictureId(2));
    assert!(
        d.fields
            .iter()
            .any(|(key, _)| *key == "show_existing_frame")
    );
    let tr = p.sample((121, 66), Component::Y).unwrap();
    assert_eq!(tr.inputs[0].note.as_deref(), Some("1407 × 38/64 · Q4"));
    assert_eq!(tr.inputs[1].note.as_deref(), Some("1344 × 26/64 · Q4"));
    assert_eq!(tr.block.predictor[tr.selected], 86);
    let edge = p.sample((125, 66), Component::Y).unwrap();
    assert!(
        edge.inputs[0]
            .reads
            .iter()
            .any(|r| r.extended_from.is_some() && r.at.0 == 127)
    );
    assert_eq!(final_sample(&edge), 83);
}

// 194×142 testsrc2, yuv420p10le, aomenc --cpu-used=2 --enable-qm=1
// --sb-size=128. Native sample oracles agree in aomdec and FFmpeg/libdav1d.
#[test]
fn quantizer_matrices_overlap_warp_and_wedge_keep_their_distinct_inputs() {
    use analyzer_playback::dependencies::ReadRole;
    let s = open(include_bytes!("av1-qm.ivf").as_slice());
    let mut c = playback().video();
    let mut trace = |i, at| {
        let f = ready(c.decode_frame(&s, FrameId(i)));
        let map = f.blocks.as_ref().unwrap();
        let probe = map.regions().unwrap();
        let tr = probe.sample(at, Component::Y).unwrap();
        assert_eq!(tr.input_error, None);
        tr
    };
    let pal = trace(0, (20, 10));
    assert!(pal.fields.iter().any(|(k, v)| *k == "QM level" && v == "5"));
    assert_eq!(pal.block.predictor[pal.selected], 201);
    assert_eq!(final_sample(&pal), 208);
    let overlap = trace(1, (25, 0));
    assert_eq!(overlap.inputs.len(), 2);
    assert!(overlap.inputs[1].note.as_ref().unwrap().contains("50/64"));
    assert_eq!(final_sample(&overlap), 324);
    let warp = trace(1, (50, 25));
    let taps = &warp.inputs[0].reads;
    assert_eq!(taps.len(), 4);
    assert_eq!(
        (taps[0].at, taps[0].role),
        ((50, 24), ReadRole::Fir([127, 1]))
    );
    assert_eq!(final_sample(&warp), 221);
    let wedge = trace(2, (170, 70));
    let [a, b] = wedge.inputs.as_slice() else {
        panic!("expected two wedge predictors")
    };
    assert_eq!(
        (a.picture, b.picture),
        (Some(PictureId(1)), Some(PictureId(0)))
    );
    assert_eq!((a.reads[0].value, b.reads[0].value), (397, 392));
    assert_eq!(a.note.as_deref(), Some("6352 × 7/64 · Q4"));
    assert_eq!(b.note.as_deref(), Some("6272 × 57/64 · Q4"));
    assert_eq!(final_sample(&wedge), 393);

    // The 8x32 luma block has a 4x16 chroma block. Its above neighbor
    // participates in OBMC (§7.11.3.9). Values from dav1d at native depth.
    let f = ready(c.decode_frame(&s, FrameId(3)));
    let probe = f.blocks.as_ref().unwrap().regions().unwrap();
    let cb = probe.sample((160, 96), Component::Cb).unwrap();
    assert_eq!(cb.input_error, None);
    assert!(
        cb.inputs
            .iter()
            .any(|input| input.note.as_deref().is_some_and(|s| s.starts_with("OBMC")))
    );
    assert_eq!(final_sample(&cb), 629);
    assert_eq!(
        final_sample(&probe.sample((166, 90), Component::Cb).unwrap()),
        502
    );
}

#[test]
fn frame_and_tile_obus_replay_in_place_with_packet_and_raw_offsets() {
    use analyzer_core::{EntityAnchor, PacketId};
    use analyzer_inputs::inspect_lineage_node;
    use wire_codec::{BitHit, InspectFocus, SyntaxValue};

    let bytes = include_bytes!("av1-tiles.ivf").as_slice();
    let wrapped = open(bytes);
    let raw = wrapped
        .frames
        .iter()
        .flat_map(|f| bytes[f.payload_range.clone()].iter().copied())
        .collect::<Vec<_>>();
    let elementary = Inputs::from_bytes("picture.obu", raw.into(), None).unwrap();
    for s in [&wrapped, &elementary] {
        let graph = s.presentation();
        let a = graph.action(graph.displays()[0].trigger).unwrap();
        let is_packet = std::ptr::eq(s, &wrapped);
        let mut packet = None;
        for (n, (&id, offset)) in a.units.iter().zip([26, 40, 974]).enumerate() {
            let unit = s.sub_unit(id).unwrap();
            let mut view = packet.take().unwrap_or_else(|| {
                let anchor = if is_packet {
                    EntityAnchor::Packet(PacketId(0))
                } else {
                    EntityAnchor::SubUnit(id)
                };
                let lineage = s.resolve_lineage(anchor);
                inspect_lineage_node(s, lineage.active_node().unwrap()).unwrap()
            });
            let original = view.raw_bytes.clone();
            let region = view.region_for_unit(s, id).unwrap();
            assert_eq!(region.start, if is_packet { offset } else { 0 });
            let prefix = view.tree.node_path(region.branch);
            let inspect = playback().unit_inspector(s, id).unwrap();
            assert!(inspect(s, unit, None, &mut || true).is_err());
            let last = unit.byte_range.len() - 1;
            let detail = inspect(s, unit, Some(InspectFocus::Byte(last)), &mut || false).unwrap();
            assert_eq!(detail.error_message, None);
            assert_eq!(
                &detail.raw_bytes[..],
                s.source.slice(unit.byte_range.clone()).unwrap()
            );
            view = view.with_unit_page(s, region, detail).unwrap();
            assert!(view.unit_loaded(id));
            assert_eq!(view.unit_error(id), None);
            assert_eq!(view.raw_bytes, original);
            let path = if n == 0 {
                format!("{prefix}.uncompressed_header.quantization_params.base_q_idx")
            } else {
                format!(
                    "{prefix}.tile[{}].tile_data.symbols.trailing_one_bit",
                    n - 1
                )
            };
            let field = view
                .tree
                .find_by_path(&path)
                .unwrap_or_else(|| panic!("missing {path}"));
            assert_eq!(
                view.tree.node_at_bit(field.span.start),
                BitHit::Node(field.id)
            );
            if n > 0 {
                let r = field.span.byte_range();
                assert!(
                    r.start >= region.start as usize && r.end <= region.start as usize + last + 1
                );
                let orig = unit.byte_range.start + r.start - region.start as usize;
                assert_eq!(
                    &original[r.clone()],
                    s.source.slice(orig..orig + r.len()).unwrap()
                );
            }
            if is_packet {
                assert_eq!(
                    view.tree.find_by_path("frame_size").unwrap().value,
                    SyntaxValue::UInt(1487)
                );
                assert!(a.units[..=n].iter().all(|&u| view.unit_loaded(u)));
                packet = Some(view);
            } else {
                assert_eq!(unit.frame_id == a.record, n == 0);
            }
        }
    }
}

#[test]
fn hidden_coded_pictures_and_redisplay_have_different_syntax() {
    use wire_codec::SyntaxValue;

    let s = open(REFS);
    let graph = s.presentation();
    let hidden = graph
        .actions_for_record(FrameId(1))
        .find(|a| a.display.is_none() && matches!(a.kind, ActionKind::Reconstruct(_)))
        .unwrap();
    let shown = graph
        .actions_for_record(FrameId(2))
        .find(|a| matches!(a.kind, ActionKind::ShowExisting { .. }))
        .unwrap();
    let inspect = |id| {
        let unit = s.sub_unit(id).unwrap();
        let f = playback().unit_inspector(&s, id).unwrap();
        f(&s, unit, None, &mut || false).unwrap()
    };
    let h = inspect(hidden.units[0]);
    assert_eq!(h.error_message, None);
    assert_eq!(
        h.tree
            .find_by_path("uncompressed_header.show_frame")
            .unwrap()
            .value,
        SyntaxValue::Bool(false)
    );
    assert!(h.tree.find_by_path("tile[0].tile_data.symbols").is_some());
    let view = inspect(shown.units[0]);
    assert_eq!(view.error_message, None);
    let ActionKind::ShowExisting { slot } = shown.kind else {
        unreachable!()
    };
    assert_eq!(
        view.tree
            .find_by_path("uncompressed_header.frame_to_show_map_idx")
            .unwrap()
            .value,
        SyntaxValue::UInt(u64::from(slot))
    );
    assert!(view.tree.find_by_path("tile[0]").is_none());
}

#[test]
fn redundant_frame_headers_validate_without_renumbering_the_tile_owners() {
    let data = include_bytes!("av1-tiles.ivf");
    let mut copy = data[58..72].to_vec();
    copy[0] = 0x3a;
    let body = [&data[44..1006], &copy, &data[1006..1531]].concat();
    let session = ivf(&[&body]);
    let g = session.presentation();
    let a = g.action(g.displays()[0].trigger).unwrap();
    assert_eq!(a.units.len(), 4);
    let unit = session.sub_unit(a.units[2]).unwrap();
    let inspect = playback().unit_inspector(&session, unit.id).unwrap();
    let view = inspect(&session, unit, None, &mut || false).unwrap();
    assert_eq!(view.error_message, None);
    assert!(
        view.tree
            .find_by_path("uncompressed_header.quantization_params.base_q_idx")
            .is_some()
    );
    let f = ready(playback().video().decode_frame(&session, a.record));
    check(&f, 0, include_bytes!("av1-tiles.yuv"), 192, 64, 8);
    let map = f.blocks.as_ref().unwrap();
    assert_eq!(map.region_at(0, 0).unwrap().unit, Some(a.units[1]));
    assert_eq!(map.region_at(191, 0).unwrap().unit, Some(a.units[3]));
    check_origin(&session, &f, (127, 32), a.units[1], 412, 7336..7343);
    check_origin(&session, &f, (128, 32), a.units[3], 416, 1353..1483);
}

fn check_origin(
    s: &AnalysisSession,
    frame: &DecodedVideoFrame,
    point: (u32, u32),
    owner: SubUnitId,
    index: usize,
    expected: std::ops::Range<u64>,
) {
    use wire_codec::{BitHit, BitPos, InspectFocus};
    let map = frame.blocks.as_ref().unwrap();
    let probe = map.regions().unwrap();
    assert!(probe.origin((frame.width(), 0).into()).is_none());
    let origin = probe.origin(point.into()).unwrap();
    assert_eq!(origin.bits, expected);
    assert_eq!(map.region_at(point.0, point.1).unwrap().unit, Some(owner));
    let unit = origin.resolve(s).unwrap();
    assert_eq!(unit.id, owner);
    let focus = InspectFocus::Byte((origin.bits.start / 8) as usize);
    let inspect = playback().unit_inspector(s, owner).unwrap();
    let view = inspect(s, unit, Some(focus), &mut || false).unwrap();
    assert_eq!(view.error_message, None);
    assert_eq!(
        &view.raw_bytes[..],
        s.source.slice(unit.byte_range.clone()).unwrap()
    );
    let block = view.tree.find_by_path(&format!("block[{index}]")).unwrap();
    assert_eq!(
        block.span.start.to_wire_bits()..block.span.end.to_wire_bits(),
        origin.bits
    );
    let BitHit::Node(mut id) = view
        .tree
        .node_at_bit(BitPos::from_total_bits(0, origin.bits.start as usize))
    else {
        panic!("the first bit should resolve inside the producing block");
    };
    while id != block.id {
        id = view.tree.nodes[id.index()].parent.unwrap();
    }
}

#[test]
fn locked_points_follow_the_coded_block_across_super_resolution_and_redisplay() {
    let foreign = open(include_bytes!("av1-10.ivf").as_slice());
    for (stream, display, producer, point, index, bits) in [
        (VIDEO, 0, 0, (0, 0), 0, 112..634),
        (VIDEO, 1, 1, (65, 49), 232, 179..180),
        (
            include_bytes!("av1-sr.ivf").as_slice(),
            0,
            0,
            (127, 95),
            372,
            19034..19069,
        ),
        // Separate hidden pictures in the same IVF packet, shown later.
        (REFS, 2, 1, (0, 0), 0, 177..228),
        (REFS, 4, 1, (127, 95), 668, 2932..2933),
    ] {
        let s = open(stream);
        let graph = s.presentation();
        let event = &graph.displays()[display];
        let picture = graph.picture(event.target.unwrap()).unwrap();
        let action = graph.action(picture.producer).unwrap();
        assert_eq!(action.record, FrameId(producer));
        assert_eq!(action.display.is_none(), picture.producer != event.trigger);
        let frame = ready(playback().video().decode_frame(&s, FrameId(display as u32)));
        check_origin(&s, &frame, point, action.units[0], index, bits);
        let probe = frame.blocks.as_ref().unwrap().regions().unwrap();
        let mut origin = probe.origin(point.into()).unwrap();
        assert!(origin.resolve(&foreign).is_none());
        origin.revision = s.revision + 1;
        assert!(origin.resolve(&s).is_none());
    }
}

#[test]
fn zero_bit_decisions_keep_sample_details_without_borrowing_a_neighboring_span() {
    let s = open(REFS);
    let frame = ready(playback().video().decode_frame(&s, FrameId(2)));
    let map = frame.blocks.as_ref().unwrap();
    let probe = map.regions().unwrap();
    let point = (12, 12);
    assert!(probe.details(point).is_some());
    assert!(probe.sample(point, Component::Y).is_ok());
    assert!(probe.origin(point.into()).is_none());
    let owner = map.region_at(point.0, point.1).unwrap().unit.unwrap();
    let unit = s.sub_unit(owner).unwrap();
    assert_eq!(unit.frame_id, FrameId(1));
    let inspect = playback().unit_inspector(&s, owner).unwrap();
    let view = inspect(&s, unit, None, &mut || false).unwrap();
    assert_eq!(view.error_message, None);
    let scope = view.tree.find_by_path("block[99]").unwrap();
    assert_eq!(scope.span.start.to_wire_bits(), 276);
    assert_eq!(scope.span.end, scope.span.start);
}

#[test]
fn raw_tile_groups_keep_distinct_byte_ranges_across_unrelated_obus() {
    let data = include_bytes!("av1-tiles.ivf");
    let padding = &[0x7a, 3, 0, 0, 0];
    let raw = [
        &data[44..72],
        padding,
        &data[72..1006],
        padding,
        &data[1006..1531],
    ]
    .concat();
    let session = Inputs::from_bytes("tiles.obu", raw.into(), None).unwrap();
    let g = session.presentation();
    assert_eq!(g.displays().len(), 1);
    let a = g.action(g.displays()[0].trigger).unwrap();
    assert_eq!(a.units.len(), 3);
    let left = session.sub_unit(a.units[1]).unwrap();
    let right = session.sub_unit(a.units[2]).unwrap();
    assert_ne!(left.frame_id, a.record);
    assert_ne!(right.frame_id, left.frame_id);
    assert_eq!(right.byte_range.start - left.byte_range.end, padding.len());
    let f = ready(playback().video().decode_frame(&session, a.record));
    check_origin(&session, &f, (127, 32), left.id, 412, 7336..7343);
    check_origin(&session, &f, (128, 32), right.id, 416, 1353..1483);
}

// libaom 3.15.3 realtime SVC, testsrc2 64x64 at 24 fps. Both spatial
// layers share each IVF record, with T0/T1 alternating. The raw reference
// is dav1d --oppoint 0 --alllayers 1 and aomdec --oppoint=0 --all-layers,
// checked byte-for-byte, including the 32x32 reconstruction preceding 64x64.
#[test]
fn scalable_av1_operating_points_preserve_nested_reconstructions() {
    use analyzer_core::{ByteSource, TrackId};
    use analyzer_inputs::{RecordingOptions, formats};
    use codec_av1::seq::Av1OperatingPointIndex;
    let source = ByteSource::from_bytes("svc.ivf", include_bytes!("av1-svc.ivf").as_slice().into());
    let planes = include_bytes!("av1-svc.yuv");
    let mut cursor = playback().video();
    const SMALL: usize = 32 * 32 * 3 / 2;
    const PAIR: usize = SMALL + 64 * 64 * 3 / 2;
    // Reuse one cursor across selections, including the same record and
    // action numbers with different picture identities.
    for (index, step, layers) in [(0, 1, 2), (3, 2, 1), (1, 2, 2), (2, 1, 1)] {
        let selected = RecordingOptions::default()
            .with_av1_operating_point(TrackId(0), Av1OperatingPointIndex::try_new(index).unwrap())
            .index_source(source.clone(), formats::IVF)
            .unwrap();
        let graph = selected.presentation();
        assert_eq!(graph.displays().len(), 8 / step * layers);
        assert_eq!(graph.pictures().len(), graph.displays().len());
        let target = FrameId(6);
        let mut polls = 0;
        let interrupted = cursor.decode_selection(&selected, target, None, || {
            polls += 1;
            polls >= 3
        });
        assert!(polls >= 3 && !matches!(interrupted, DecodeState::Ready(_)));
        // Repair after cancellation must start from this source's selected
        // references. Exercise a backward seek after the sequential pass.
        for i in (0..8).step_by(step).chain([0, 6]) {
            let id = FrameId(i as u32);
            let actions = graph
                .displays_for_record(id)
                .map(|d| d.trigger)
                .collect::<Vec<_>>();
            assert_eq!(actions.len(), layers);
            for (layer, action) in actions.iter().enumerate() {
                if i == 6 {
                    let unit_id = graph.action(*action).unwrap().units[0];
                    let unit = selected.sub_unit(unit_id).unwrap();
                    let inspect = playback().unit_inspector(&selected, unit_id).unwrap();
                    let view = inspect(&selected, unit, None, &mut || false).unwrap();
                    assert_eq!(view.error_message, None);
                }
                let f = ready(cursor.decode_selection(&selected, id, Some(*action), || false));
                let size = if layer == 0 { 32 } else { 64 };
                check(&f, 0, &planes[i * PAIR + layer * SMALL..], size, size, 8);
            }
            // Record selection resolves the last retained spatial layer.
            let f = ready(cursor.decode_frame(&selected, id));
            let size = if layers == 1 { 32 } else { 64 };
            check(
                &f,
                0,
                &planes[i * PAIR + (layers - 1) * SMALL..],
                size,
                size,
                8,
            );
        }
    }
}
