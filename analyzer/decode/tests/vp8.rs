// libvpx, single-threaded. The full 4:2:0 planes were decoded independently.
// ffmpeg -f lavfi -i testsrc2=size=50x34:rate=10 -frames:v 7 -an -pix_fmt yuv420p
//   -c:v libvpx -threads 1 -deadline best -cpu-used 0 -b:v 128k -g 4
//   -auto-alt-ref 0 -lag-in-frames 0 -f ivf vp8.ivf
// ffmpeg -i vp8.ivf -fps_mode passthrough -pix_fmt yuv420p -f rawvideo vp8.yuv
use analyzer_core::{AnalysisSession, FrameId};
use analyzer_decode::{DecodeState, DecodedVideoFrame, VideoDecoder, playback};
use analyzer_inputs::Inputs;
use tokio_util::bytes::Bytes;

const VIDEO: &[u8] = include_bytes!("vp8.ivf");
const PLANES: &[u8] = include_bytes!("vp8.yuv");
const Y: usize = 50 * 34;
const FRAME: usize = Y * 3 / 2;

fn open(bytes: impl Into<Bytes>) -> AnalysisSession {
    Inputs::from_bytes("vp8.ivf", bytes.into(), None).unwrap()
}

fn check(state: DecodeState, index: usize) -> DecodedVideoFrame {
    let DecodeState::Ready(frame) = state else {
        panic!("missing VP8 picture {index}: {state:?}")
    };
    assert_eq!(
        (frame.width, frame.height, frame.source_bit_depth),
        (50, 34, 8)
    );
    assert_eq!(frame.pts_ms, index as i64 * 100);
    let expected = &PLANES[index * FRAME..][..FRAME];
    assert_eq!(frame.y_plane, &expected[..Y]);
    assert_eq!(frame.u_plane, &expected[Y..Y + Y / 4]);
    assert_eq!(frame.v_plane, &expected[Y + Y / 4..]);
    assert_eq!(
        frame.yuv_at(49, 33),
        Some([
            expected[Y - 1],
            expected[Y + Y / 4 - 1],
            expected[FRAME - 1]
        ])
    );
    frame
}

#[test]
fn vp8_preview_and_thumbnails_seek_to_exact_ffmpeg_planes() {
    let s = open(VIDEO);
    let mut cursor = playback().video();
    assert_eq!(s.frames.len(), 7);
    for index in [0, 1, 2, 3, 4, 5, 6, 1, 0, 6, 3, 3] {
        let id = FrameId(index);
        let preview = check(cursor.decode_frame(&s, id), index as usize);
        assert!(cursor.supports_thumbnail(&s, id));
        let thumbnail = check(cursor.decode_thumbnail(&s, id, || false), index as usize);
        assert!(thumbnail.blocks.is_none());
        assert_eq!(preview.probe_pixel(19, 16), thumbnail.probe_pixel(19, 16));
    }
}

fn hidden() -> Vec<u8> {
    let s = open(VIDEO);
    let mut bytes = VIDEO.to_vec();
    // Change only show_frame. FFmpeg emits the same six remaining pictures.
    bytes[s.frames[1].payload_range.start] &= !0x10;
    bytes
}

#[test]
fn vp8_hidden_picture_updates_the_dpb_but_never_substitutes_a_display() {
    let s = open(hidden());
    let mut cursor = playback().video();
    assert_eq!(s.presentation().has_display(FrameId(1)), Some(false));
    assert!(!cursor.supports_thumbnail(&s, FrameId(1)));
    check(cursor.decode_frame(&s, FrameId(0)), 0);
    assert!(matches!(
        cursor.decode_frame(&s, FrameId(1)),
        DecodeState::Undecodable { .. }
    ));
    check(cursor.decode_frame(&s, FrameId(2)), 2);
    check(cursor.decode_thumbnail(&s, FrameId(3), || false), 3);
    check(playback().video().decode_frame(&s, FrameId(2)), 2);
}

#[test]
fn vp8_interrupted_and_damaged_replays_never_leak_references() {
    let valid = open(VIDEO);
    let mut cursor = playback().video();
    let mut polls = 0;
    let (state, blocked) = cursor.decode_for_scan(&valid, FrameId(3), || {
        polls += 1;
        polls >= 3
    });
    assert!(matches!(state, DecodeState::Undecodable { .. }));
    assert_eq!(blocked, None);
    check(cursor.decode_frame(&valid, FrameId(1)), 1);
    // Leave a syntactically complete first partition and remove the token payload.
    let mut broken = VIDEO.to_vec();
    let range = valid.frames[1].payload_range.clone();
    let tag = u32::from_le_bytes(broken[range.start..range.start + 4].try_into().unwrap());
    let size = 3 + ((tag & 0xffffff) >> 5);
    broken[range.start - 12..range.start - 8].copy_from_slice(&size.to_le_bytes());
    broken.drain(range.start + size as usize..range.end);
    let mut damaged = open(broken);
    assert!(!damaged.frames[1].is_corrupted);
    // A damaged target is still inspectable. The same record cannot
    // establish decoder state for the following frame.
    damaged.frames[1].is_corrupted = true;
    let inspect_record = |index: usize| {
        let id = damaged.frames[index].sub_units[0];
        let inspect = playback().unit_inspector(&damaged, id).unwrap();
        inspect(&damaged, damaged.sub_unit(id).unwrap(), None, &mut || false)
    };
    let view = inspect_record(1).unwrap();
    assert!(view.error_message.is_some());
    assert!(
        view.tree
            .find_by_path("control_partition.symbols")
            .is_some()
    );
    assert!(!view.tree.diagnostics.is_empty());
    assert!(inspect_record(2).is_err());
    damaged.frames[1].is_corrupted = false;
    for id in [1, 2, 3] {
        assert!(matches!(
            cursor.decode_frame(&damaged, FrameId(id)),
            DecodeState::Undecodable { .. }
        ));
    }
    check(cursor.decode_frame(&damaged, FrameId(4)), 4);
    check(cursor.decode_frame(&valid, FrameId(2)), 2);
}

#[test]
fn vp8_locks_reconstruct_every_visible_component_and_track_hidden_origins() {
    use analyzer_core::presentation::PictureId;
    use analyzer_playback::reconstruction::{Component, ResidualSource};
    let s = open(hidden());
    let mut cursor = playback().video();
    let mut counts = [0u32; 7];
    for index in [0, 2, 3, 4, 5, 6] {
        let frame = check(cursor.decode_frame(&s, FrameId(index)), index as usize);
        let map = frame.blocks.as_ref().unwrap();
        let native = map.regions().unwrap();
        let edge = map.region_at(49, 33).unwrap();
        assert_eq!((edge.index, edge.rect.width, edge.rect.height), (11, 2, 2));
        assert!(native.layout((50, 33)).is_none());
        let last = native.layout((49, 33)).unwrap();
        assert_eq!((last.transform.width, last.transform.height), (2, 2));
        for y in 0..frame.height {
            for x in 0..frame.width {
                let point = (x, y);
                let details = native.details(point).unwrap();
                let id = details.picture;
                assert_eq!(id, PictureId(index));
                if index == 0 {
                    assert!(
                        details.slots.iter().all(|s| s.before.is_none()
                            && s.after == Some(id)
                            && s.motion.is_none())
                    );
                }
                if index == 2 {
                    assert_eq!(details.slots[0].before, Some(PictureId(1)));
                    if details.slots[0].motion.is_some() {
                        counts[0] += 1;
                    }
                }
                let expected = frame.yuv_at(x, y).unwrap();
                for (p, component) in Component::ALL.into_iter().enumerate() {
                    let sample = native.sample(point, component).unwrap_or_else(|err| {
                        panic!("frame {index} {point:?} {component:?} {details:?}: {err:?}")
                    });
                    let i = sample.selected;
                    let block = &sample.block;
                    assert_eq!(
                        (i32::from(block.predictor[i]) + block.residual[i]).clamp(0, 255),
                        i32::from(block.pre_filter[i])
                    );
                    let result = sample
                        .stages
                        .last()
                        .map_or(block.pre_filter[i], |f| f.values[i]);
                    assert_eq!(result, u16::from(expected[p]));
                    let input = &sample.inputs[0];
                    if let Some(picture) = input.picture {
                        assert!(
                            details
                                .slots
                                .iter()
                                .any(|slot| slot.before == Some(picture) && slot.motion.is_some())
                        );
                    }
                    let observed = [
                        false,
                        result != block.pre_filter[i],
                        input.reads.len() > 1 && input.motion.is_some(),
                        block.dc.is_some(),
                        matches!(block.source, ResidualSource::Coded(_)),
                        matches!(block.source, ResidualSource::Skip),
                        !input.defaults.is_empty(),
                    ];
                    for (which, hit) in observed.into_iter().enumerate().skip(1) {
                        if hit {
                            counts[which] += 1;
                        }
                    }
                }
            }
        }
    }
    // Hidden reference, changed by loop filter, fractional motion, Y2,
    // coded transform, explicit skip, and border defaults in this fixture.
    assert_eq!(counts, [1156, 516, 128, 3584, 11136, 8904, 2712]);
}

// libvpx two-pass testsrc2=size=96x66:rate=24, 40 frames, 62k, GOP 30,
// -deadline good -cpu-used 0 -threads 1 -lag-in-frames 16 -auto-alt-ref 1.
// First five IVF records, including the encoder's own invisible second
// record. Reference is FFmpeg's second displayed picture (raw yuv420p).
#[test]
fn vp8_real_altref_update_and_motion() {
    use analyzer_core::presentation::PictureId;
    use analyzer_playback::reconstruction::Component;
    let s = open(&include_bytes!("vp8-altref.ivf")[..]);
    let expected = include_bytes!("vp8-altref.yuv");
    assert_eq!(s.presentation().has_display(FrameId(1)), Some(false));
    let mut cursor = playback().video();
    let mut hidden = 0;
    for index in [2, 3, 4] {
        let state = cursor.decode_frame(&s, FrameId(index));
        let DecodeState::Ready(frame) = state else {
            panic!("{state:?}")
        };
        if index == 2 {
            assert_eq!(frame.y_plane, &expected[..6336]);
            assert_eq!(frame.u_plane, &expected[6336..7920]);
            assert_eq!(frame.v_plane, &expected[7920..]);
        }
        let probe = frame.blocks.as_ref().unwrap().regions().unwrap();
        for y in (0..66).step_by(4) {
            for x in (0..96).step_by(4) {
                let report = probe.details((x, y)).unwrap();
                if index == 2 {
                    assert_eq!(report.slots[2].before, Some(PictureId(1)));
                    assert_eq!(report.slots[0].before, Some(PictureId(0)));
                }
                if report.slots[2].motion.is_some() {
                    hidden += 1;
                    if (index, x, y) == (2, 80, 16) {
                        let mv = report.slots[2].motion.unwrap();
                        assert_eq!((mv.delta, mv.denominator.get()), ([-8, 0], 4));
                        assert_eq!(report.mode, "SPLITMV");
                        let sample = probe.sample((x, y), Component::Y).unwrap();
                        assert_eq!(sample.inputs[0].picture, Some(PictureId(1)));
                    }
                }
                for c in Component::ALL {
                    probe.sample((x, y), c).unwrap();
                }
            }
        }
    }
    assert_eq!(hidden, 64);
}

#[test]
fn vp8_known_intra_and_inter_samples_match_decoder_stages() {
    use analyzer_playback::reconstruction::Component;
    let s = open(hidden());
    let mut cursor = playback().video();
    for (index, point, component, mode, predict, residual, before, output) in [
        (0, (4, 1), Component::Y, "B_PRED", 73, 1, 74, 73),
        (2, (0, 0), Component::Cb, "SPLITMV", 222, -133, 89, 89),
    ] {
        let frame = check(cursor.decode_frame(&s, FrameId(index)), index as usize);
        let regions = frame.blocks.as_ref().unwrap().regions().unwrap();
        assert_eq!(regions.details(point).unwrap().mode, mode);
        let sample = regions.sample(point, component).unwrap();
        let i = sample.selected;
        assert_eq!(
            (
                sample.block.predictor[i],
                sample.block.residual[i],
                sample.block.pre_filter[i],
                sample.stages.last().unwrap().values[i]
            ),
            (predict, residual, before, output)
        );
        if component == Component::Cb {
            let mv = sample.inputs[0].motion.unwrap();
            assert_eq!((mv.delta, mv.denominator.get()), ([0, 6], 8));
            assert!(
                sample.inputs[0]
                    .reads
                    .iter()
                    .any(|r| r.extended_from.is_some())
            );
        }
    }
}

#[test]
fn truncated_coefficients_keep_the_same_path_on_every_page() {
    use codec_vp8::decode::{CaptureMode, DecodeError, Decoded, Decoder, FrameRequest};
    use wire_codec::{InspectOptions, NodeStatus, WireInspectWith};

    // Drop the last 1500 bytes of the first picture, well after page one.
    let video = include_bytes!("vp8-segments.ivf");
    let len = u32::from_le_bytes(video[32..36].try_into().unwrap()) as usize - 1500;
    let input = Bytes::from_static(&video[44..44 + len]);
    for options in [
        InspectOptions::new(),
        InspectOptions::new().with_arithmetic_page(0, 2048),
        InspectOptions::new().with_arithmetic_page(len - 1, 2048),
    ] {
        let report = Decoded::inspect_bytes_with_options(
            input.clone(),
            FrameRequest {
                decoder: &mut Decoder::new(),
                origin: (),
                capture: CaptureMode::None,
                cancelled: &mut || false,
            },
            options,
        );
        assert!(matches!(report.parsed, Err(DecodeError::Truncated)));
        let tree = report.tree;
        assert!(!tree.output_budget_exhausted);
        let diagnostic = &tree.diagnostics[0];
        let field = tree.get(diagnostic.node_id).unwrap();
        assert_eq!(field.status, NodeStatus::Truncated);
        assert_eq!(field.span, diagnostic.span);
        assert_eq!(field.span.byte_range(), len - 1..len);
        assert_eq!(
            tree.node_path(field.id),
            "compressed_partitions.token_partitions.token_partition[0].symbols.macroblock[12].transform[22].more_coefficients[12]"
        );
    }
}

#[test]
fn vp8_segmentation_is_effective_per_macroblock() {
    // First three frames of testsrc2=128x96:rate=24, libvpx realtime,
    // -threads 1 -cpu-used 4 -b:v 150k -minrate 150k -maxrate 150k -bufsize 200k.
    let s = open(&include_bytes!("vp8-segments.ivf")[..]);
    let mut decoder = playback().video();
    for index in 0..3 {
        let state = decoder.decode_frame(&s, FrameId(index));
        let DecodeState::Ready(frame) = state else {
            panic!("{state:?}")
        };
        let map = frame.blocks.as_ref().unwrap().regions().unwrap();
        let expected = [
            [("0", "4"), ("0", "4")],
            [("1", "25"), ("0", "51")],
            [("0", "55"), ("1", "27")],
        ];
        for ((segment, q), x) in expected[index as usize].iter().zip([0, 32]) {
            let data = map.details((x, 0)).unwrap();
            assert!(
                data.fields
                    .iter()
                    .any(|(k, v)| *k == "segment_id" && v == segment)
            );
            assert!(data.fields.iter().any(|(k, v)| *k == "Q index" && v == q));
            if index == 0 {
                // Nonzero mode deltas do not turn on a disabled loop filter.
                assert!(
                    data.fields
                        .iter()
                        .any(|(k, v)| *k == "level / sharpness" && v == "0 / 0")
                );
            }
        }
        assert_eq!(frame.y_plane[4000], [47, 48, 51][index as usize]);
    }
}

#[test]
fn vp8_replacing_a_source_or_key_picture_replaces_the_reference_geometry() {
    let base = open(VIDEO);
    let second: &[u8] = include_bytes!("vp8-segments.ivf");
    let mut joined = VIDEO.to_vec();
    joined.extend_from_slice(&second[32..]);
    let combined = open(joined);
    let mut cursor = playback().video();
    check(cursor.decode_frame(&base, FrameId(0)), 0);
    let standalone = open(second);
    let DecodeState::Ready(expected) = cursor.decode_frame(&standalone, FrameId(1)) else {
        panic!("replacement session failed");
    };
    assert_eq!((expected.width, expected.height), (128, 96));
    check(cursor.decode_frame(&combined, FrameId(6)), 6);
    let DecodeState::Ready(next) = cursor.decode_frame(&combined, FrameId(8)) else {
        panic!("replacement keyframe failed");
    };
    assert_eq!(next.y_plane, expected.y_plane);
    assert_eq!(next.u_plane, expected.u_plane);
    assert_eq!(next.v_plane, expected.v_plane);
    assert_eq!(next.blocks.unwrap().picture_geometry().crop.width, 128);
    check(cursor.decode_frame(&combined, FrameId(2)), 2);
}

fn single_mb(payload: &[u8]) -> AnalysisSession {
    let mut bytes = VIDEO[..32].to_vec();
    bytes[12..16].copy_from_slice(&[16, 0, 16, 0]);
    bytes[24..28].copy_from_slice(&1u32.to_le_bytes());
    bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&0u64.to_le_bytes());
    bytes.extend_from_slice(payload);
    open(bytes)
}

#[test]
fn vp8_clamps_the_segment_index_before_the_component_deltas() {
    // libvpx (ffmpeg -c:v libvpx -i ... -pix_fmt yuv420p -f rawvideo -).
    // Both segments have a U DC level of 4. The first sets Q = 0 - 10
    // and UV DC delta = +15, the second Q = 125 + 10 and delta = -12.
    let mut cursor = playback().video();
    for (payload, expected) in [
        (
            &[
                0x50, 0x01, 0x00, 0x9d, 0x01, 0x2a, 0x10, 0x00, 0x10, 0x00, 0x2a, 0x2a, 0x00, 0x00,
                0x00, 0x07, 0xc8, 0x00, 0x0d, 0xc0, 0x9b, 0xff, 0x10, 0x00,
            ],
            137,
        ),
        (
            &[
                0x50, 0x01, 0x00, 0x9d, 0x01, 0x2a, 0x10, 0x00, 0x10, 0x00, 0x2a, 0x28, 0x00, 0x00,
                0x1f, 0x47, 0x28, 0x00, 0x0d, 0xc0, 0x9b, 0xff, 0x10, 0x00,
            ],
            192,
        ),
    ] {
        let s = single_mb(payload);
        let DecodeState::Ready(frame) = cursor.decode_frame(&s, FrameId(0)) else {
            panic!("missing picture");
        };
        assert_eq!(frame.u_plane[0], expected);
        let map = frame.blocks.unwrap();
        let cb = map
            .regions()
            .unwrap()
            .sample((0, 0), analyzer_playback::reconstruction::Component::Cb)
            .unwrap();
        assert_eq!(cb.block.pre_filter[0], u16::from(expected));
    }
}

#[test]
fn vp8_truncated_arithmetic_window_cannot_create_a_reference() {
    let payload = [
        0x30, 0x01, 0x00, 0x9d, 0x01, 0x2a, 0x10, 0x00, 0x10, 0x00, 0x28, 0x00, 0x00, 0x00, 0x05,
        0x48, 0x00, 0x0d, 0xc0, 0x9b, 0xff, 0x10, 0x00,
    ];
    let mut cursor = playback().video();
    let s = single_mb(&payload);
    assert!(matches!(
        cursor.decode_frame(&s, FrameId(0)),
        DecodeState::Ready(..)
    ));
    // The shortened partition still parses the same symbols if zero-filled.
    let broken = single_mb(&payload[..payload.len() - 1]);
    assert!(!broken.frames[0].is_corrupted);
    assert!(matches!(
        cursor.decode_frame(&broken, FrameId(0)),
        DecodeState::Undecodable { .. }
    ));
}

#[test]
fn wire_inspection_replays_hidden_units_without_replacing_a_preview() {
    let s = open(hidden());
    let mut cursor = playback().video();
    check(cursor.decode_frame(&s, FrameId(0)), 0);
    let id = s.frames[1].sub_units[0];
    let inspect = playback().unit_inspector(&s, id).unwrap();
    let unit = s.sub_unit(id).unwrap();
    let view = inspect(&s, unit, None, &mut || false).unwrap();
    assert!(view.error_message.is_none(), "{:?}", view.error_message);
    assert_eq!(
        &view.raw_bytes[..],
        s.source.slice(unit.byte_range.clone()).unwrap()
    );
    assert_eq!(
        view.tree.find_by_path("show_frame").unwrap().value,
        wire_codec::SyntaxValue::Bool(false)
    );
    assert!(
        view.tree
            .find_by_path("loop_filter.loop_filter_level")
            .is_some()
    );
    assert!(
        view.tree
            .nodes
            .iter()
            .any(|n| n.coding == wire_codec::BitCoding::Arithmetic)
    );
    assert!(inspect(&s, unit, None, &mut || true).is_err());
    check(cursor.decode_frame(&s, FrameId(2)), 2);
}

// 522×1 macroblocks. The libvpx key is a horizontal ramp (31..203),
// U=98 and V=145. The following hand-coded, all-skip interframes retain
// all three slots. Accumulate sixteen ±1023 quarter-sample deltas, then
// code the last legal step or one step beyond it. In the sign-bias case
// GOLDEN negates a LAST predictor. The last four records are invalid.
// FFmpeg and libvpx agree on every legal plane. Each luma row repeats,
// so the independent raw fixture stores one row per displayed picture.
const MOTION: &[u8] = include_bytes!("vp8-motion.ivf");
const MOTION_ROWS: &[u8] = include_bytes!("vp8-motion.y");

#[test]
fn vp8_motion_boundaries_keep_the_first_failing_decision_and_prior_slots() {
    use codec_vp8::decode::{
        CaptureMode, Component, DecodeError, Decoded, Decoder, FrameRequest, MotionComponent,
    };
    use wire_codec::{ByteReader, NodeStatus, WireDecodeWith, WireInspectWith};

    let session = open(MOTION);
    assert_eq!(session.frames.len(), 9);
    let mut ordinary = Decoder::new();
    let mut traced = Decoder::new();
    let mut video = playback().video();
    let width = 8352;
    for (i, frame) in session.frames.iter().enumerate() {
        let id = frame.sub_units[0];
        let indexed = session.sub_unit(id).unwrap();
        let bytes = session
            .source
            .slice_bytes(indexed.byte_range.clone())
            .unwrap();
        let mut input = ByteReader::new(bytes.clone());
        let plain = Decoded::decode_with(
            &mut input,
            FrameRequest {
                decoder: &mut ordinary,
                origin: i,
                capture: CaptureMode::None,
                cancelled: &mut || false,
            },
        );
        let (report, suffix) = Decoded::inspect_prefix_with(
            bytes.clone(),
            FrameRequest {
                decoder: &mut traced,
                origin: i,
                capture: CaptureMode::Blocks,
                cancelled: &mut || false,
            },
        );
        assert_eq!(input.into_inner(), suffix);
        assert!(suffix.is_empty());
        if i >= 5 {
            let (address, sub, value, field) = [
                (16, None, 16_384, "motion_vector[1].mv_sign"),
                (256, None, -16_385, "motion_vector[1].mv_sign"),
                (16, Some(2), 16_384, "subblock[2].motion_vector[1].mv_sign"),
                (257, None, 16_384, "mv_mode"),
            ][i - 5];
            for result in [plain, report.parsed] {
                assert!(
                    matches!(result, Err(DecodeError::MotionVector {
                    macroblock, subblock, component:MotionComponent::Column, value:actual
                }) if (macroblock, subblock, actual) == (address, sub, value)),
                    "record {i}: {:?}",
                    result.err()
                );
            }
            let tree = report.tree;
            let bad = tree.get(tree.diagnostics[0].node_id).unwrap();
            assert_eq!(bad.status, NodeStatus::Invalid);
            assert_eq!(bad.span, tree.diagnostics[0].span);
            assert_eq!(
                tree.node_path(bad.id),
                format!(
                    "compressed_partitions.control_partition.symbols.macroblock[{address}].{field}"
                )
            );
            continue;
        }
        let plain = plain.unwrap();
        let result = report.parsed.unwrap();
        assert!(report.tree.diagnostics.is_empty());
        let inspection = result.inspection.unwrap();
        let expected = &MOTION_ROWS[i * width..][..width];
        for decoded in [plain.picture.unwrap(), result.picture.unwrap()] {
            assert!(
                decoded.visible(Component::Y).all(|row| row == expected),
                "record {i}"
            );
            for (c, value) in [(Component::U, 98), (Component::V, 145)] {
                assert!(decoded.visible(c).flatten().all(|&v| v == value));
            }
        }
        assert_eq!(plain.references.next, [0; 3]);
        assert_eq!(result.references.next, [0; 3]);
        let DecodeState::Ready(preview) = video.decode_frame(&session, frame.id) else {
            panic!("record {i}")
        };
        assert!(
            preview
                .y_plane
                .chunks_exact(width)
                .all(|row| row == expected)
        );
        if i != 0 {
            let (x, value) = [
                (16 * 16, 16_383),
                (256 * 16, -16_384),
                (16 * 16 + 8, 16_383),
                (257 * 16, 16_383),
            ][i - 1];
            assert_eq!(inspection.motion(x, 0, Component::Y).unwrap().x, value);
            let details = preview
                .blocks
                .as_ref()
                .unwrap()
                .regions()
                .unwrap()
                .details((x, 0))
                .unwrap();
            let slot = &details.slots[usize::from(i == 4)];
            assert_eq!(slot.before, Some(analyzer_core::presentation::PictureId(0)));
            let vector = slot.motion.unwrap();
            assert_eq!((vector.delta, vector.denominator.get()), ([value, 0], 4));
        }
    }

    // No damaged update may poison the prior references.
    let frame = &session.frames[1];
    let follow = session
        .source
        .slice_bytes(frame.payload_range.clone())
        .unwrap();
    for decoder in [&mut ordinary, &mut traced] {
        let retry = Decoded::decode_with_exact(
            follow.clone(),
            FrameRequest {
                decoder,
                origin: 9,
                capture: CaptureMode::None,
                cancelled: &mut || false,
            },
        )
        .unwrap();
        assert_eq!(retry.references.prior, [Some(0); 3]);
        assert!(
            retry
                .picture
                .unwrap()
                .visible(Component::Y)
                .all(|row| row == &MOTION_ROWS[width..2 * width])
        );
    }
}
