//! AV2 content interpretation provenance across physical records and displays.
use std::path::Path;

use analyzer_inputs::{
    AnalysisSession, EntityAnchor, FrameId, FrameKind, Inputs, SubUnitId, VideoColor, av2_signal,
    indexed_video_color,
    ingest::{
        elementary::{FrameSyntax, assemblies},
        video_color,
    },
    inspect_lineage_node,
};
use codec_av2::{assembly::Av2RandomAccess, content::Av2Color};
use tokio_util::bytes::Bytes;
use wire_codec::{BitHit, BitPos, SyntaxValue};

const IVF: &[u8] = include_bytes!("svt-av2.ivf");
const BT709: &[u8] = &[3, 0x60, 0x60, 0x34];
const PQ: &[u8] = &[3, 0x60, 0x60, 0x44];
// §6.10.6, Table 6.13. Local point 1 selects M0/T0. Both declarations
// specify BT.709 full swing, and only the LCR requires a sequence selector.
const OPS: &[u8] = &[9, 0x48, 9, 0, 4, 3, 0x30, 4, 0x40, 0x40];
const STUDIO: &[u8] = &[9, 0x48, 9, 0, 4, 3, 0x20, 4, 0x40, 0x40];
const LCR: &[u8] = &[5, 0x40, 4, 0, 0x23, 0x40];

fn declared_key(prefix: &[u8], select_lcr: bool, ci: &[u8]) -> Vec<u8> {
    let mut sequence = IVF[46..68].to_vec();
    if select_lcr {
        sequence[4] = 0x20;
    }
    [&IVF[44..46], prefix, &sequence, ci, &IVF[68..286]].concat()
}

fn key(ci: &[u8]) -> Vec<u8> {
    [&IVF[44..68], ci, &IVF[68..286]].concat()
}

fn elementary(parts: &[&[u8]]) -> AnalysisSession {
    Inputs::from_bytes(
        "color.av2",
        parts.concat().into(),
        Some(Path::new("color.av2")),
    )
    .unwrap()
}

fn ivf_bytes(records: &[&[u8]]) -> Bytes {
    let mut input = IVF[..32].to_vec();
    input[24..28].copy_from_slice(&(records.len() as u32).to_le_bytes());
    for (tick, payload) in records.iter().enumerate() {
        input.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        input.extend_from_slice(&(tick as u64).to_le_bytes());
        input.extend_from_slice(payload);
    }
    input.into()
}

fn ivf(records: &[&[u8]]) -> AnalysisSession {
    Inputs::from_bytes("color.ivf", ivf_bytes(records), None).unwrap()
}

#[test]
#[ignore = "requires the AVM v1.0.0 avmdec reference decoder on PATH"]
fn avm_accepts_the_changed_presentation_without_changing_either_picture() {
    use std::{
        io::{Seek, Write},
        process::Command,
    };
    let decode = |second: &[u8]| {
        let mut source = tempfile::tempfile().unwrap();
        source
            .write_all(&ivf_bytes(&[&IVF[44..286], second]))
            .unwrap();
        source.rewind().unwrap();
        let output = Command::new("avmdec")
            .args([
                "--codec=av2",
                "--i420",
                "--rawvideo",
                "--threads=1",
                "--output-bit-depth=8",
                "-o",
                "-",
                "-",
            ])
            .stdin(source)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    };
    let pixels = decode(&key(&[]));
    assert_eq!(pixels.len(), 2 * 128 * 96 * 3 / 2);
    for second in [
        key(BT709),
        key(&[6, 0x60, 0x60, 1, 0x22, 1, 0x34]),
        declared_key(OPS, false, &[]),
        declared_key(LCR, true, &[]),
    ] {
        assert!(pixels == decode(&second));
    }
}

#[test]
fn selected_layer_colors_keep_their_real_obu_across_raw_and_split_ivf_records() {
    let signal = Some(VideoColor::new(1, 1, 1, true));
    for (declaration, selected) in [(OPS, false), (LCR, true)] {
        let data = declared_key(declaration, selected, &[]);
        let split = 2 + declaration.len();
        for (session, start) in [
            (elementary(&[&data]), 2),
            (ivf(&[&data]), 46),
            (ivf(&[&data[..split], &data[split..]]), 46),
        ] {
            let frames = assemblies(&session).unwrap().frames();
            assert_eq!(frames.len(), 1);
            let frame = &frames[0];
            let FrameSyntax::Av2 {
                sequence,
                content,
                color,
                ..
            } = frame.syntax
            else {
                panic!("AV2")
            };
            assert_eq!(content, None);
            assert_eq!(color.map(av2_signal), signal);
            assert_eq!(indexed_video_color(&session, frame.record), signal);
            assert_eq!(video_color(&session, frame.record), None);
            let configs = session.presentation().configurations();
            assert_eq!(configs.len(), 1);
            let config = &configs[0];
            assert_eq!(config.units, [sequence, SubUnitId(1)]);
            let source = &session.sub_units[1];
            assert_eq!(source.byte_range, start..start + declaration.len());
            assert!(
                session
                    .configuration_spans(config.id)
                    .any(|s| s.range == source.byte_range)
            );
            if source.frame_id != frame.record {
                assert_eq!(indexed_video_color(&session, source.frame_id), None);
            }
        }
    }
}

#[test]
fn point_color_persists_across_sequences_until_replaced_cleared_or_reset() {
    let clear = [3, 0x48, 8, 0x40];
    let no_color = [8, 0x48, 9, 0, 0, 2, 0, 0x44, 0x40];
    let reset = [3, 0x48, 0x80, 0x40];
    let full = Some(VideoColor::new(1, 1, 1, true));
    let limited = Some(VideoColor::new(1, 1, 1, false));
    let updates = [OPS, &[], STUDIO, &clear, OPS, &no_color, OPS, &reset];
    let records = updates.map(|d| declared_key(d, false, &[]));
    let records = records.each_ref().map(Vec::as_slice);
    for session in [elementary(&records), ivf(&records)] {
        let frames = assemblies(&session).unwrap().frames();
        assert_eq!(frames.len(), records.len());
        for (frame, expected) in frames
            .iter()
            .zip([full, full, limited, None, full, None, full, None])
        {
            let FrameSyntax::Av2 { content, color, .. } = frame.syntax else {
                panic!("AV2")
            };
            assert_eq!(content, None);
            assert_eq!(color.map(av2_signal), expected);
            assert_eq!(indexed_video_color(&session, frame.record), expected);
        }
    }
}

#[test]
fn a_temporal_mask_selects_both_the_color_and_its_origin() {
    // The key and a later regular frame at T1 are independently decoded by AVM.
    let sequence: &[u8] = &[
        0x16, 4, 0x80, 0x0a, 4, 0x19, 0xbf, 0xdf, 0x54, 0x20, 0xf1, 0x77, 0x34, 0x98, 0xc5, 0x95,
        0x8b, 0xf7, 0xa6, 0xe6, 0x8a, 0xd0, 0x80,
    ];
    let mut t1 = IVF[298..530].to_vec();
    t1[4] |= 1;
    let full = Some(VideoColor::new(1, 1, 1, true));
    for (mask, expected) in [(0x40, None), (0xc0, full)] {
        let mut point = OPS.to_vec();
        point[8] = mask;
        let key = [&IVF[44..46], &point, sequence, &IVF[68..286]].concat();
        for s in [elementary(&[&key, &t1]), ivf(&[&key, &t1])] {
            let frames = assemblies(&s).unwrap().frames();
            assert_eq!(frames.len(), 2);
            assert_eq!(indexed_video_color(&s, frames[0].record), full);
            let frame = &frames[1];
            let FrameSyntax::Av2 {
                header,
                color,
                content,
                ..
            } = frame.syntax
            else {
                panic!("AV2")
            };
            assert_eq!(header.tlayer_id(), 1);
            assert_eq!(content, None);
            assert_eq!(color.map(av2_signal), expected);
            assert_eq!(indexed_video_color(&s, frame.record), expected);
            let graph = s.presentation();
            let action = graph.actions_for_record(frame.record).next().unwrap();
            let origins = &graph
                .configuration(action.configuration.unwrap())
                .unwrap()
                .units;
            assert_eq!(origins.contains(&SubUnitId(1)), expected.is_some());
        }
    }
}

#[test]
fn selected_declarations_can_supply_unspecified_components_but_cannot_override_ci() {
    // Explicit (2,1,1) and (1,2,2), full range, independent slots.
    let matrix = [12, 0x48, 9, 0, 4, 6, 0, 0x40, 0x20, 0x30, 4, 0x40, 0x40];
    let primaries = [12, 0x48, 17, 0, 4, 6, 0, 0x20, 0x40, 0x50, 4, 0x40, 0x40];
    let reserved = [9, 0x48, 9, 0, 4, 3, 0xa8, 2, 0x20, 0x40]; // preset 6
    let full = Some(VideoColor::new(1, 1, 1, true));
    for (prefix, selected, ci, expected) in [
        ([matrix, primaries].concat(), false, &[][..], full),
        ([LCR, &matrix].concat(), true, &[], full),
        ([LCR, &reserved].concat(), true, &[], full),
        (reserved.to_vec(), false, &[], None),
        ([LCR, STUDIO].concat(), true, &[], None),
        (OPS.to_vec(), false, &[3, 0x60, 0, 0x40], full),
        (
            OPS.to_vec(),
            false,
            PQ,
            Some(VideoColor::new(9, 16, 9, false)),
        ),
    ] {
        let s = ivf(&[&declared_key(&prefix, selected, ci)]);
        let frames = assemblies(&s).unwrap().frames();
        assert_eq!(frames.len(), 1, "{prefix:x?}");
        let FrameSyntax::Av2 { content, color, .. } = frames[0].syntax else {
            panic!("AV2")
        };
        assert_eq!(content.is_some(), !ci.is_empty());
        assert_eq!(color.map(av2_signal), expected, "{prefix:x?}");
        assert_eq!(indexed_video_color(&s, FrameId(0)), expected);
    }
}

#[test]
fn inactive_or_disagreeing_declarations_do_not_choose_a_color_for_the_viewer() {
    let pair = [13, 0x48, 10, 0, 4, 3, 0x30, 4, 0x40, 3, 0x20, 4, 0x40, 0x40];
    let s = ivf(&[
        &declared_key(LCR, false, &[]),
        &declared_key(&pair, false, &[]),
        &declared_key(OPS, false, PQ),
        &key(&[]),
    ]);
    assert_eq!(assemblies(&s).unwrap().frames().len(), 4);
    assert_eq!(indexed_video_color(&s, FrameId(0)), None);
    assert_eq!(indexed_video_color(&s, FrameId(1)), None);
    assert_eq!(
        indexed_video_color(&s, FrameId(2)),
        Some(VideoColor::new(9, 16, 9, false))
    );
    assert_eq!(
        indexed_video_color(&s, FrameId(3)),
        Some(VideoColor::new(1, 1, 1, true))
    );
}

#[test]
fn later_closed_key_adds_a_real_color_origin_without_rewriting_the_first_picture() {
    let second = key(BT709);
    let raw = elementary(&[&IVF[44..286], &second]);
    let framed = ivf(&[&IVF[44..286], &second]);
    let signal = Some(VideoColor::new(1, 1, 1, true));
    for (session, first, next, start) in [(&raw, 2, 6, 266), (&framed, 0, 1, 322)] {
        let index = assemblies(session).unwrap();
        assert_eq!(index.frames().len(), 2);
        assert_eq!(indexed_video_color(session, FrameId(first)), None);
        assert_eq!(indexed_video_color(session, FrameId(next)), signal);
        assert_eq!(video_color(session, FrameId(next)), None);
        assert_eq!(session.frames[next as usize].kind, FrameKind::VideoKey);
        let FrameSyntax::Av2 {
            access,
            sequence,
            content,
            color,
            ..
        } = index.frames()[1].syntax
        else {
            panic!("expected an AV2 frame")
        };
        assert_eq!(access, Av2RandomAccess::Closed);
        assert_eq!(sequence, SubUnitId(4));
        assert_eq!(content, Some(SubUnitId(5)));
        assert_eq!(color, Some(Av2Color::try_new(1, 1, 1, true).unwrap()));
        assert_eq!(color.map(av2_signal), signal);
        let graph = session.presentation();
        assert_eq!(graph.configurations().len(), 2);
        assert_eq!(graph.configurations()[0].units, [SubUnitId(1)]);
        let active = &graph.configurations()[1];
        assert_eq!(active.units, [sequence, SubUnitId(5)]);
        assert!(
            session
                .configuration_spans(active.id)
                .map(|s| s.range)
                .eq([start - 22..start, start..start + 4])
        );
        let unit = &session.sub_units[5];
        assert_eq!(unit.byte_range, start..start + 4);
        let lineage = session.resolve_lineage(EntityAnchor::SubUnit(unit.id));
        let view = inspect_lineage_node(session, lineage.active_node().unwrap()).unwrap();
        assert!(view.error_message.is_none());
        let range = view
            .tree
            .find_by_path("content_interpretation_obu.ci_full_range_flag")
            .unwrap();
        assert_eq!(range.value, SyntaxValue::Bool(true));
        assert_eq!(range.span.start, BitPos::from_total_bits(0, 27));
        assert_eq!(
            view.tree.node_at_bit(range.span.start),
            BitHit::Node(range.id)
        );
    }
    assert_eq!(indexed_video_color(&raw, FrameId(5)), None);
}

#[test]
fn split_ivf_prefix_and_implicit_picture_keep_the_original_ci_record() {
    // The prefix, key and two regular frames have four different timestamps.
    // The last record displays both itself and the earlier implicit picture.
    let prefix = [&IVF[44..68], PQ].concat();
    let s = ivf(&[&prefix, &IVF[68..286], &IVF[298..530], &IVF[530..551]]);
    let index = assemblies(&s).unwrap();
    assert_eq!(index.frames().len(), 3);
    assert_eq!(s.sub_units[2].frame_id, FrameId(0));
    assert_eq!(s.sub_units[2].byte_range, 68..72);
    assert_eq!(s.sub_units[3].byte_range, 84..302);
    assert_eq!(index.frames()[0].group, 0..4);
    let expected = Some(VideoColor::new(9, 16, 9, false));
    for (i, frame) in index.frames().iter().enumerate() {
        let FrameSyntax::Av2 { content, color, .. } = frame.syntax else {
            panic!("AV2")
        };
        assert_eq!(frame.record, FrameId(i as u32 + 1));
        assert_eq!(content, Some(SubUnitId(2)));
        assert_eq!(color.map(av2_signal), expected);
    }
    let config = &s.presentation().configurations()[0];
    assert_eq!(s.presentation().configurations().len(), 1);
    assert!(
        s.configuration_spans(config.id)
            .map(|s| s.range)
            .eq([46..68, 68..72])
    );
    assert_eq!(indexed_video_color(&s, FrameId(0)), None);
    assert_eq!(indexed_video_color(&s, FrameId(1)), expected);
    assert_eq!(indexed_video_color(&s, FrameId(2)), expected);
    assert_eq!(s.presentation().displays_for_record(FrameId(3)).count(), 2);
    assert_eq!(indexed_video_color(&s, FrameId(3)), None);
}

#[test]
fn one_container_record_with_different_presentations_cannot_choose_a_color() {
    let both = [key(BT709), key(PQ)].concat();
    let s = ivf(&[&both]);
    assert_eq!(s.presentation().displays_for_record(FrameId(0)).count(), 2);
    assert_eq!(indexed_video_color(&s, FrameId(0)), None);
    let index = assemblies(&s).unwrap();
    for (i, signal) in [
        VideoColor::new(1, 1, 1, true),
        VideoColor::new(9, 16, 9, false),
    ]
    .into_iter()
    .enumerate()
    {
        let FrameSyntax::Av2 { content, color, .. } = index.frames()[i].syntax else {
            panic!("AV2")
        };
        assert_eq!(content, Some(SubUnitId((i * 4 + 2) as u32)));
        assert_eq!(color.map(av2_signal), Some(signal));
    }
}

#[test]
fn a_show_existing_instruction_selects_the_hidden_producers_declaration() {
    let hidden = [8, 0x10, 0xe4, 4, 0x0f, 0x80, 0, 0, 0xb0];
    let show = [2, 0x30, 0xc6];
    let s = elementary(&[&IVF[44..68], BT709, &hidden, &show]);
    let graph = s.presentation();
    assert_eq!(graph.pictures().len(), 1);
    let selected = graph.displays_for_record(FrameId(4)).next().unwrap();
    assert_eq!(selected.target, Ok(graph.pictures()[0].id));
    assert_eq!(indexed_video_color(&s, FrameId(3)), None);
    assert_eq!(
        indexed_video_color(&s, FrameId(4)),
        Some(VideoColor::new(1, 1, 1, true))
    );
}

#[test]
fn explicit_show_existing_observes_the_point_active_at_display() {
    let producer = declared_key(OPS, false, &[]);
    // Re-display slot zero with a new order hint, after an OPS replacement.
    let display = [&IVF[44..46], STUDIO, &[3, 0x30, 0xc0, 0x0c]].concat();
    let s = ivf(&[&producer, &display]);
    let frames = assemblies(&s).unwrap().frames();
    assert_eq!(frames.len(), 2);
    let FrameSyntax::Av2 { color, .. } = frames[0].syntax else {
        panic!("AV2")
    };
    assert_eq!(color.map(av2_signal), Some(VideoColor::new(1, 1, 1, true)));
    assert_eq!(
        indexed_video_color(&s, FrameId(1)),
        Some(VideoColor::new(1, 1, 1, false))
    );
}

#[test]
fn empty_reserved_or_reset_ci_has_no_assigned_color_and_no_stale_triplet() {
    let empty = [3, 0x60, 0, 0x40];
    let reserved = [3, 0x60, 0x60, 0xaa];
    let explicit = [6, 0x60, 0x60, 1, 0x21, 0xe1, 0xf4];
    let s = ivf(&[
        &key(BT709),
        &key(&empty),
        &key(&reserved),
        &key(&explicit),
        &key(&[]),
    ]);
    assert_eq!(
        indexed_video_color(&s, FrameId(0)),
        Some(VideoColor::new(1, 1, 1, true))
    );
    let index = assemblies(&s).unwrap();
    for i in [1, 2, 4] {
        let FrameSyntax::Av2 { content, color, .. } = index.frames()[i].syntax else {
            panic!("AV2")
        };
        assert_eq!(content.is_some(), i != 4);
        assert_eq!(color, None);
        assert_eq!(indexed_video_color(&s, FrameId(i as u32)), None);
    }
    // AV2 reserves transfer code 15. H.273's assigned transfer 15 cannot
    // be inferred, but the matrix, primary and range evidence remain.
    assert_eq!(
        indexed_video_color(&s, FrameId(3)),
        Some(VideoColor {
            primaries: Some(9),
            transfer: None,
            matrix: Some(15),
            full_range: Some(true),
        })
    );
}

#[test]
fn an_invalid_update_points_to_the_ci_and_recovery_uses_the_next_key() {
    let s = elementary(&[&key(BT709), &IVF[298..300], PQ, &IVF[300..530], &key(PQ)]);
    let index = assemblies(&s).unwrap();
    assert_eq!(index.frames().len(), 2);
    assert_eq!(index.frames()[0].group, 0..4);
    assert_eq!(index.frames()[1].group, 7..11);
    assert!(
        s.sub_units[5]
            .label
            .contains("av2.content_interpretation_change"),
        "{}",
        s.sub_units[5].label
    );
    assert!(!s.sub_units[7].label.contains("assembly"));
    assert_eq!(
        indexed_video_color(&s, FrameId(3)),
        Some(VideoColor::new(1, 1, 1, true))
    );
    assert_eq!(indexed_video_color(&s, FrameId(6)), None);
    assert_eq!(
        indexed_video_color(&s, FrameId(10)),
        Some(VideoColor::new(9, 16, 9, false))
    );
    assert_eq!(
        s.presentation().configurations()[1].units,
        [SubUnitId(8), SubUnitId(9)]
    );
}
