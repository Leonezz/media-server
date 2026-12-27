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
    let decode = |ci: &[u8]| {
        let mut source = tempfile::tempfile().unwrap();
        source
            .write_all(&ivf_bytes(&[&IVF[44..286], &key(ci)]))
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
    let pixels = decode(&[]);
    assert_eq!(pixels.len(), 2 * 128 * 96 * 3 / 2);
    for ci in [BT709, &[6, 0x60, 0x60, 1, 0x22, 1, 0x34]] {
        assert!(pixels == decode(ci));
    }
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
