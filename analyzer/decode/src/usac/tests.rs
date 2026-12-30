mod spatial;

use super::*;
use analyzer_core::TrackId;
use analyzer_inputs::{Inputs, demo, record_preview_compatible};
use codec_aac::usac_frame::{SynthesisLimit, UnsupportedTool};
use wire_codec::{BitWrite, MsbBitWriter};
use yams_diagnostics::find_source;

// 48 kHz mono. FIRST has one active band, NEXT uses its arithmetic model.
// Checkpoints at sample 318 use a direct double-precision cosine sum.
const MONO: &[u8] = &[0xf9, 0x46, 0x23, 0x21, 0, 0];
const MONO_768: &[u8] = &[0xf9, 0x46, 0x23, 0x01, 0, 0];
const FIRST: &[u8] = &[0x94, 0x80, 0x10, 0x49, 0xe3, 0x6c];
const NEXT: &[u8] = &[0x14, 0x80, 0x17, 0xd1, 0x70];
// The TCX header identifies the preceding channel as FD.
const LPD: &[u8] = &[0xc6, 0x40, 0x00, 0x30, 0x0f, 0xdb, 0xfb, 0x00];
const PRE_ROLL: &[u8] = &[0xf9, 0x46, 0x23, 0x21, 0x1c, 0xc0, 0];
const ROLL_FIRST: &[u8] = &[0x8a, 0x40, 0x08, 0x24, 0xf1, 0xb6];
const ROLL_MISSING: &[u8] = &[0x06, 0x40, 0x0b, 0xe8, 0xb8];
// Same TCX data as LPD after the absent pre-roll flag.
const ROLL_LPD: &[u8] = &[0xa3, 0x20, 0x00, 0x18, 0x07, 0xed, 0xfd, 0x80];
const EMPTY: &[u8] = &[0x80, 0, 0];
const IPF: &[u8] = &[
    0xc1, 0x20, 0x20, 0, 0xd1, 0x48, 1, 4, 0x9e, 0x36, 0xc0, 0, 0,
];

fn file(chunks: &[(&[u8], &[&[u8]])]) -> AnalysisSession {
    Inputs::from_bytes("fd.m4a", demo::build_mp4a_chunks(chunks, None), None).unwrap()
}

#[test]
fn contextual_inspection_recovers_the_model_only_inside_the_same_run() {
    use crate::audio::expanded_unit;

    for asc in [MONO, MONO_768] {
        let s = file(&[(asc, &[FIRST, NEXT])]);
        let view = expanded_unit(&s, FrameId(2));
        let tree = &view.tree;
        assert!(tree.find_by_path("previous_window_missing").is_none());
        assert!(tree.find_by_path("coded_data").is_none());
        assert!(tree.find_by_path("arith_data[0].arith_finish").is_some());
        let alignment = tree.find_by_path("byte_alignment").unwrap();
        assert_eq!(alignment.span.wire_bits(), 2);
    }
    for (s, id) in [
        (file(&[(MONO, &[NEXT])]), 1),
        (file(&[(MONO, &[FIRST]), (MONO, &[NEXT])]), 3),
        (file(&[(MONO, &[FIRST, &[0xc0], NEXT])]), 3),
    ] {
        let view = expanded_unit(&s, FrameId(id));
        let tree = &view.tree;
        assert!(tree.find_by_path("previous_window_missing").is_some());
        assert!(tree.find_by_path("arith_data[0]").is_none());
        assert_eq!(
            tree.find_by_path("coded_data").unwrap().span.wire_bits(),
            19
        );
    }
}

#[test]
fn bad_transition_drops_only_the_history_before_the_next_reset() {
    use crate::audio::expanded_unit;
    // Both TCX packets align alone. Ingestion can now detect the
    // second packet's incorrect FD expectation from the preceding LPD.
    let tcx = &[0xc6, 0x50, 0, 0x30, 0x0f, 0xd8][..];
    let s = file(&[(MONO, &[tcx, LPD, NEXT, FIRST, NEXT])]);
    let damaged: Vec<_> = s
        .frames
        .iter()
        .filter(|f| f.is_corrupted)
        .map(|f| f.id)
        .collect();
    assert_eq!(damaged, [FrameId(2)]);
    let missing = expanded_unit(&s, FrameId(3));
    assert!(
        missing
            .tree
            .find_by_path("previous_window_missing")
            .is_some()
    );
    assert!(missing.tree.find_by_path("coded_data").is_some());
    let restored = expanded_unit(&s, FrameId(5));
    assert!(
        restored
            .tree
            .find_by_path("previous_window_missing")
            .is_none()
    );
    assert!(
        restored
            .tree
            .find_by_path("arith_data[0].arith_finish")
            .is_some()
    );
}

const ROLL_TRANSITION: &[u8] = &[
    0xc1, 0x20, 0x20, 0x00, 0xd4, 0x65, 0x00, 0x03, 0x00, 0xfd, 0x91, 0x90, 0x00, 0x0c, 0x03, 0xf6,
    0xfe, 0xc0,
];

#[test]
fn mdat_replaces_only_the_selected_cold_verdict_and_keeps_sibling_coordinates() {
    use analyzer_core::{DecodeState, EntityAnchor, Expansion, inspect_lineage_node};
    use wire_codec::InspectFocus;

    let pair = &[ROLL_FIRST, ROLL_TRANSITION][..];
    let aac = &[0x21, 0x10, 0x04, 0x60, 0x8c, 0x1c][..];
    let s = file(&[(PRE_ROLL, pair), (PRE_ROLL, pair), (&[0x11, 0x90], &[aac])]);
    let ids = [FrameId(2), FrameId(5)];
    let packet = s.frame(ids[0]).unwrap().packet_ids[0];
    let stack = s.resolve_lineage(EntityAnchor::Packet(packet));
    let mut view = inspect_lineage_node(&s, stack.active_node().unwrap()).unwrap();
    let aac = s.frame(FrameId(7)).unwrap().sub_units[0];
    for id in [ids[0], ids[1], FrameId(7)] {
        let sample = view
            .tree
            .nodes
            .iter()
            .find(|n| view.sample_at(n.id) == Some(id))
            .unwrap()
            .id;
        assert!(view.expand(&s, Expansion::Node(sample)).unwrap());
    }
    assert_eq!(view.inspection_summary().decode, DecodeState::Failed);
    assert!(view.inspection_summary().coverage.root_ok);
    // Attaching the independent AAC branch must not freeze the two
    // provisional USAC failures into a permanent container verdict.
    let region = view.region_for_unit(&s, aac).unwrap();
    let read = crate::playback().unit_inspector(&s, aac).unwrap();
    let detail = read(&s, s.sub_unit(aac).unwrap(), None, &mut || false).unwrap();
    view = view.with_unit_page(&s, region, detail).unwrap();
    assert_eq!(view.inspection_summary().decode, DecodeState::Failed);
    for (i, id) in ids.into_iter().enumerate() {
        let uid = s.frame(id).unwrap().sub_units[0];
        let unit = s.sub_unit(uid).unwrap();
        let region = view.region_for_unit(&s, uid).unwrap();
        let base = u64::from(region.start) * 8;
        assert!(base > 0);
        let read = crate::playback().unit_inspector(&s, uid).unwrap();
        let inspect = |offset| read(&s, unit, Some(InspectFocus::Byte(offset)), &mut || false);
        assert!(inspect(ROLL_TRANSITION.len()).is_err());
        let detail = inspect(ROLL_TRANSITION.len() - 1).unwrap();
        view = view.with_unit_page(&s, region, detail).unwrap();
        assert_eq!(view.region_for_unit(&s, uid), Some(region));
        assert!(view.unit_error(uid).is_none());
        assert!(view.tree.nodes.iter().any(|n| n.name() == "byte_alignment"
            && n.span.start.to_wire_bits() == base + 139
            && n.span.end.to_wire_bits() == base + 144));
        if i == 0 {
            assert_eq!(view.inspection_summary().decode, DecodeState::Failed);
            assert!(!view.tree.diagnostics.is_empty());
        }
    }
    assert_eq!(view.inspection_summary().decode, DecodeState::Ok);
    assert!(view.tree.diagnostics.is_empty());
}

#[test]
fn a_standalone_unit_replaces_its_cold_budget_and_omitted_failure() {
    use analyzer_core::{DecodeState, EntityAnchor, ExpansionError, inspect_lineage_node};
    use wire_codec::BitSpan;

    let s = file(&[(PRE_ROLL, &[ROLL_FIRST, ROLL_TRANSITION])]);
    let uid = s.frame(FrameId(2)).unwrap().sub_units[0];
    let stack = s.resolve_lineage(EntityAnchor::SubUnit(uid));
    let mut cold = inspect_lineage_node(&s, stack.active_node().unwrap()).unwrap();
    let region = cold.region_for_unit(&s, uid).unwrap();
    let read = crate::playback().unit_inspector(&s, uid).unwrap();
    let detail = read(&s, s.sub_unit(uid).unwrap(), None, &mut || false).unwrap();
    assert_eq!(cold.inspection_summary().decode, DecodeState::Failed);
    assert_eq!(detail.inspection_summary().decode, DecodeState::Ok);
    // The same transition failure can occur after the node budget.
    cold.tree.output_budget_exhausted = true;
    cold.tree.omitted_child_failure = true;
    let view = cold.with_unit_page(&s, region, detail.clone()).unwrap();
    assert_eq!(view.inspection_summary(), detail.inspection_summary());
    assert_eq!(view.tree.nodes, detail.tree.nodes);
    assert!(view.tree.diagnostics.is_empty());
    assert!(view.unit_loaded(uid));
    assert!(view.error_message.is_none());

    let mut short = detail.clone();
    short.tree.nodes[0].span = BitSpan::from_byte_range(0, ROLL_TRANSITION.len() - 1);
    assert!(matches!(
        view.with_unit_page(&s, region, short),
        Err(ExpansionError::NoMatch)
    ));

    let mut unsupported = detail.clone();
    unsupported.tree.nodes[0].status = wire_codec::NodeStatus::Invalid;
    unsupported.error_message = Some(analyzer_core::InspectMessage::Unsupported {
        summary: "tool".into(),
        cause: yams_diagnostics::reason!("test.usac.unsupported"),
    });
    let reported = view.with_unit_page(&s, region, unsupported).unwrap();
    assert_eq!(
        reported.inspection_summary().decode,
        DecodeState::Unsupported
    );
    assert!(reported.unit_error(uid).is_some());
    assert!(reported.error_message.is_none());

    let mut limited = detail;
    limited.tree.output_budget_exhausted = true;
    limited.tree.omitted_child_failure = true;
    let refreshed = view.with_unit_page(&s, region, limited).unwrap();
    assert!(refreshed.tree.output_budget_exhausted);
    assert!(refreshed.tree.omitted_child_failure);
    assert_eq!(refreshed.inspection_summary().decode, DecodeState::Failed);
}

#[test]
fn replacing_nested_usac_limits_keeps_other_samples_and_independent_record_errors() {
    use analyzer_core::{DecodeState, EntityAnchor, Expansion, inspect_lineage_node};

    let s = file(&[(MONO, &[FIRST, FIRST])]);
    let f = s.frame(FrameId(1)).unwrap();
    let stack = s.resolve_lineage(EntityAnchor::Packet(f.packet_ids[0]));
    let mut view = inspect_lineage_node(&s, stack.active_node().unwrap()).unwrap();
    let sample = |v: &analyzer_core::InspectView, id| {
        v.tree
            .nodes
            .iter()
            .find(|n| v.sample_at(n.id) == Some(id))
            .unwrap()
            .id
    };
    // Simulate a failed field omitted by the cold codec reader. Both mounts
    // move the node ids and coalesce the codec's limit into a root notice.
    let inspect = |anchor| {
        let stack = s.resolve_lineage(anchor);
        inspect_lineage_node(&s, stack.active_node().unwrap()).unwrap()
    };
    let mut child = inspect(EntityAnchor::Frame(f.id));
    let parent = child.tree.find_by_path("sample_data").unwrap().id;
    child.tree.clear_children(parent).unwrap();
    let mut cold = inspect(EntityAnchor::SubUnit(f.sub_units[0])).tree;
    cold.output_budget_exhausted = true;
    cold.omitted_child_failure = true;
    child.mount_unit(parent, cold, None);
    let first = sample(&view, f.id);
    let offset = view.tree.get(first).unwrap().span.start.byte;
    view.mount_record(first, offset, child.clone()).unwrap();
    let attach = |view: &analyzer_core::InspectView, id, clipped| {
        let uid = s.frame(id).unwrap().sub_units[0];
        let read = crate::playback().unit_inspector(&s, uid).unwrap();
        let mut detail = read(&s, s.sub_unit(uid).unwrap(), None, &mut || false).unwrap();
        detail.tree.output_budget_exhausted = clipped;
        detail.tree.omitted_child_failure = clipped;
        view.with_unit_page(&s, view.region_for_unit(&s, uid).unwrap(), detail)
            .unwrap()
    };
    for record in [&child, &view] {
        assert_eq!(record.inspection_summary().decode, DecodeState::Failed);
        assert!(record.tree.diagnostics.iter().any(|d| d.is_budget_notice()));
        let repaired = attach(record, f.id, false);
        assert_eq!(repaired.inspection_summary().decode, DecodeState::Ok);
        assert!(!repaired.tree.output_budget_exhausted && !repaired.tree.omitted_child_failure);
        assert!(repaired.tree.diagnostics.is_empty());
    }
    let mut view = attach(&view, FrameId(1), true);
    let second = sample(&view, FrameId(2));
    assert!(view.expand(&s, Expansion::Node(second)).unwrap());
    let view = attach(&view, FrameId(2), true);
    let view = attach(&view, FrameId(1), false);
    assert_eq!(view.inspection_summary().decode, DecodeState::Failed);
    assert!(view.tree.output_budget_exhausted && view.tree.omitted_child_failure);
    assert!(view.tree.diagnostics.iter().any(|d| d.is_budget_notice()));
    let mut damaged = view.clone();
    damaged.error_message = Some(analyzer_core::InspectMessage::Invalid(
        "sample table".into(),
    ));
    let damaged = attach(&damaged, FrameId(2), false);
    assert_eq!(damaged.inspection_summary().decode, DecodeState::Failed);
    let view = attach(&view, FrameId(2), false);
    assert_eq!(view.inspection_summary().decode, DecodeState::Ok);
    assert!(!view.tree.output_budget_exhausted && !view.tree.omitted_child_failure);
    assert!(view.tree.diagnostics.is_empty());
}

#[test]
fn continuous_synthesis_history_replaces_a_bad_cold_tcx_transition() {
    // An LPD random-access child precedes an outer TCX packet expecting
    // FD. Only the uninterrupted stream supplies that predecessor.
    let s = file(&[(PRE_ROLL, &[ROLL_FIRST, ROLL_TRANSITION])]);
    assert!(!s.frame(FrameId(2)).unwrap().is_corrupted);
    let view = crate::audio::expanded_unit(&s, FrameId(2));
    assert!(view.error_message.is_none());
    assert!(view.tree.diagnostics.is_empty());
    assert_eq!(
        view.inspection_summary().decode,
        analyzer_core::DecodeState::Ok
    );
    assert!(view.inspection_summary().coverage.root_ok);
    assert!(
        view.tree
            .nodes
            .iter()
            .any(|n| n.name() == "byte_alignment" && n.span.end.byte == 18)
    );
}

#[test]
fn sbr_preprocessing_tracks_the_effective_selection_through_replay() {
    let asc = &[0xf9, 0x46, 0x23, 0x61, 0, 0x0b, 0x20];
    let first = CONVENTIONAL_FD;
    let on = &[
        0x14, 0x80, 0x18, 0x24, 0xf1, 0xb6, 0xa1, 0, 0, 0x32, 0x3a, 0, 0xbb, 0x29, 0, 0x20,
    ];
    let reuse = &[
        0x14, 0x80, 0x18, 0x24, 0xf1, 0xb6, 0, 0, 0x19, 0x1d, 0, 0x5d, 0x94, 0x80, 0x10,
    ];
    let off = &[
        0x14, 0x80, 0x18, 0x24, 0xf1, 0xb6, 0xa0, 0, 0, 0x32, 0x3a, 0, 0xbb, 0x29, 0, 0x20,
    ];
    let s = file(&[(asc, &[first, on, reuse, off, reuse])]);
    let caps = s.track_capabilities(TrackId(0)).unwrap();
    assert!(caps.preview_compatible && caps.syntax_inspectable);
    let mut cursor = crate::playback().audio();
    for id in [1, 2, 3, 4, 5, 3] {
        let chunk = cursor.decode_audio(&s, FrameId(id)).unwrap();
        let probe = chunk.probe.unwrap();
        let grid = probe
            .regions
            .iter()
            .find(|r| r.label.starts_with("SBR · "))
            .unwrap();
        let selected = grid
            .fields
            .iter()
            .any(|(k, v)| *k == "SBR preprocessing" && v == "Enabled");
        assert_eq!(selected, matches!(id, 2 | 3));
        assert_eq!(grid.sources[0].frame_id, FrameId(id));
    }
}

#[test]
fn inter_tes_reports_the_selected_factor_including_explicit_zero() {
    let asc = &[0xf9, 0x46, 0x23, 0x61, 0, 0x4b, 0x20];
    let selected = &[
        0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x04, 0, 0x03, 0x23, 0xa0, 0x1d, 0x76, 0x52, 0, 0x40,
    ];
    let zero = &[0x14, 0x80, 0x17, 0xd1, 0x70, 0x1c, 0, 0, 0, 0, 0x02, 0];
    let absent = &[
        0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x04, 0, 0x03, 0x23, 0xa0, 0x05, 0xd9, 0x48, 0x01,
    ];
    let s = file(&[(asc, &[selected, zero, absent])]);
    let caps = s.track_capabilities(TrackId(0)).unwrap();
    assert!(caps.preview_compatible && caps.syntax_inspectable);
    let mut cursor = crate::playback().audio();
    for (id, gamma) in [(1, Some("4")), (2, Some("0")), (3, None)] {
        let chunk = cursor.decode_audio(&s, FrameId(id)).unwrap();
        let probe = chunk.probe.unwrap();
        let region = probe
            .regions
            .iter()
            .find(|r| r.label.starts_with("SBR 0 "))
            .unwrap();
        let factor = region
            .fields
            .iter()
            .find_map(|(k, v)| (*k == "inter-TES γ").then_some(v.as_str()));
        assert_eq!(factor, gamma);
        assert_eq!(region.samples, 0..2048);
        assert_eq!(region.sources[0].frame_id, FrameId(id));
    }
}

#[test]
fn preprocessing_belongs_to_the_shared_or_individual_grids() {
    let asc = &[0xf9, 0x46, 0x43, 0x62, 0x04, 0x0b, 0x20];
    let coupled = &[
        0x85, 0x20, 0x04, 0x12, 0x78, 0xdb, 0, 0, 0, 0xe0, 0, 0x40, 0, 0x02, 0x81, 0x80, 0x0c,
        0x30, 0, 0x18, 0, 0,
    ];
    let separate = &[
        0x80, 0, 0x01, 0x48, 0x01, 0x04, 0x9e, 0x36, 0xc0, 0xc0, 0, 0, 0x02, 0, 0, 0x0c, 0, 0,
        0xa0, 0xc1, 0x80, 0, 0xc0, 0, 0,
    ];
    let s = file(&[(asc, &[coupled, separate])]);
    let mut cursor = crate::playback().audio();
    for (id, expected_grids) in [(1, 1), (2, 2)] {
        let chunk = cursor.decode_audio(&s, FrameId(id)).unwrap();
        let probe = chunk.probe.unwrap();
        let grids: Vec<_> = probe
            .regions
            .iter()
            .filter(|r| r.label.starts_with("SBR · "))
            .collect();
        assert_eq!(grids.len(), expected_grids);
        for grid in grids {
            assert!(
                grid.fields
                    .iter()
                    .any(|(key, value)| *key == "SBR preprocessing" && value == "Enabled")
            );
            assert_eq!(grid.sources[0].frame_id, FrameId(id));
        }
    }
}

#[test]
fn coupled_inter_tes_fields_follow_the_output_that_was_shaped() {
    use analyzer_playback::AudioChannels;
    let asc = &[0xf9, 0x46, 0x43, 0x62, 0x04, 0x4b, 0x20];
    let au = &[
        0x85, 0x20, 0x04, 0x12, 0x78, 0xdb, 0x52, 0, 0x41, 0x27, 0x8d, 0xb0, 0x18, 0, 0x06, 0,
        0x01, 0x54, 0x0c, 0x01, 0xcc, 0x30, 0, 0x18, 0, 0,
    ];
    let s = file(&[(asc, &[au])]);
    let chunk = crate::playback()
        .audio()
        .decode_audio(&s, FrameId(1))
        .unwrap();
    let probe = chunk.probe.unwrap();
    let mut factors = [None; 2];
    for region in &probe.regions {
        for (key, value) in &region.fields {
            if *key == "inter-TES γ" {
                let AudioChannels::Output(ch) = region.channels else {
                    panic!("the shared grid does not own per-channel shaping");
                };
                assert!(region.label.starts_with("SBR 0 "));
                assert!(factors[ch].replace(value.as_str()).is_none());
                assert_eq!(region.samples, 0..2048);
                assert_eq!(region.sources[0].frame_id, FrameId(1));
            }
        }
    }
    assert_eq!(factors, [Some("1"), Some("4")]);
}

#[test]
fn eight_to_three_maps_eight_envelopes_to_the_output_clock() {
    let asc = &[0xf9, 0x46, 0x23, 0x41, 0, 0x4b, 0x20];
    let au = &[
        0x94, 0x80, 0x10, 0x49, 0xe3, 0x6c, 0x04, 0xc0, 0, 0x03, 0x23, 0xa0, 0x01, 0x91, 0xd0,
        0x08, 0x32, 0x3a, 0x01, 0x46, 0x47, 0x40, 0x30, 0xc8, 0xe8, 0x07, 0x19, 0x1d, 0, 0xc3,
        0x23, 0xa0, 0x14, 0x64, 0x74, 0x03, 0xae, 0xc5, 0xd9, 0x48, 0x01,
    ];
    assert_eight_envelopes(asc, au, 768, 256, 4875.);
}

#[test]
fn four_to_one_maps_eight_envelopes_to_the_output_clock() {
    // Zero-band FD with inter-TES. Six high-band patches start at QMF 9.
    let asc = &[0xf9, 0x46, 0x23, 0x81, 0, 0x4b, 0x20];
    let au = &[
        0x80, 0, 0, 0x13, 0, 0, 0x0c, 0x8e, 0x80, 0x06, 0x47, 0x40, 0x20, 0xc8, 0xe8, 0x05, 0x19,
        0x1d, 0, 0xc3, 0x23, 0xa0, 0x1c, 0x64, 0x74, 0x03, 0x0c, 0x8e, 0x80, 0x51, 0x91, 0xd0,
        0x0e, 0xbb, 0x17, 0x65, 0x20, 0x04,
    ];
    assert_eight_envelopes(asc, au, 1024, 512, 3375.);
}

fn assert_eight_envelopes(asc: &[u8], au: &[u8], core: usize, span: usize, crossover: f32) {
    let s = file(&[(asc, &[au, au])]);
    let mut cursor = crate::playback().audio();
    let cold = cursor.decode_audio(&s, FrameId(2)).unwrap();
    let first = cursor.decode_audio(&s, FrameId(1)).unwrap();
    let second = cursor.decode_audio(&s, FrameId(2)).unwrap();
    assert_eq!(second.samples, cold.samples);
    assert_ne!(second.samples, first.samples);
    assert_eq!(
        (second.sample_rate, second.samples.len()),
        (48_000, 8 * span)
    );
    let probe = second.probe.unwrap();
    assert_eq!(probe.regions[0].series[0].values.len(), core);
    let grid = probe
        .regions
        .iter()
        .find(|r| r.label.starts_with("SBR · "))
        .unwrap();
    assert_eq!(grid.series[0].values[0], crossover);
    let envelopes = probe
        .regions
        .iter()
        .filter(|r| r.series.iter().any(|s| s.label == "Envelope energy"))
        .collect::<Vec<_>>();
    assert_eq!(envelopes.len(), 8);
    for (i, e) in envelopes.into_iter().enumerate() {
        assert_eq!(e.samples, i * span..(i + 1) * span);
        assert_eq!(e.sources, grid.sources);
    }
}

#[test]
fn eight_to_three_clips_the_variable_grid_at_the_actual_output_edge() {
    let asc = &[0xf9, 0x46, 0x23, 0x41, 0, 0x0b, 0x20];
    // FIXVAR ends at row 38. VARFIX resumes at row 6 in the next AU.
    let first = &[
        0x94, 0x80, 0x10, 0x49, 0xe3, 0x6c, 0x0d, 0xc0, 0, 0x64, 0x74, 0x01, 0x76, 0x52, 0, 0x40,
    ];
    let next = &[
        0x94, 0x80, 0x10, 0x49, 0xe3, 0x6c, 0x06, 0xc0, 0, 0x64, 0x74, 0x01, 0x76, 0x52, 0, 0x40,
    ];
    assert_variable_grid(
        asc,
        first,
        next,
        4875.,
        [("0..38", 0..2048), ("6..32", 384..2048)],
    );
}

#[test]
fn four_to_one_retains_the_transmitted_tail_beyond_the_pcm_boundary() {
    let asc = &[0xf9, 0x46, 0x23, 0x81, 0, 0x0b, 0x20];
    let first = &[
        0x80, 0, 0, 0x37, 0, 0x01, 0x91, 0xd0, 0x05, 0xd9, 0x48, 0x01,
    ];
    let next = &[
        0x80, 0, 0, 0x1b, 0, 0x01, 0x91, 0xd0, 0x05, 0xd9, 0x48, 0x01,
    ];
    assert_variable_grid(
        asc,
        first,
        next,
        3375.,
        [("0..76", 0..4096), ("12..64", 768..4096)],
    );
}

fn assert_variable_grid(
    asc: &[u8],
    first: &[u8],
    next: &[u8],
    crossover: f32,
    intervals: [(&str, std::ops::Range<usize>); 2],
) {
    let s = file(&[(asc, &[first, next])]);
    let mut cursor = crate::playback().audio();
    for (id, (slots, expected)) in [1, 2].into_iter().zip(intervals) {
        let frame = cursor.decode_audio(&s, FrameId(id)).unwrap();
        let probe = frame.probe.unwrap();
        let grid = probe
            .regions
            .iter()
            .find(|r| r.label.starts_with("SBR · "))
            .unwrap();
        assert_eq!(grid.samples, 0..expected.end);
        assert_eq!(grid.series[0].values[0], crossover);
        let envelope = probe
            .regions
            .iter()
            .find(|r| r.series.iter().any(|s| s.label == "Envelope energy"))
            .unwrap();
        assert_eq!(envelope.samples, expected);
        assert!(
            envelope
                .fields
                .iter()
                .any(|(key, value)| *key == "QMF slots" && value == slots)
        );
    }
}

#[test]
fn two_lfe_outputs_keep_their_core_ranges_without_sbr_packets() {
    // Explicit LFE and LFE2 with a 768-sample core and an 8:3 clock.
    let asc = &[0xf9, 0x46, 0x03, 0x40, 0x10, 0xf4, 0x34];
    let frame = &[
        0xd2, 0, 0x41, 0x27, 0x8d, 0xb5, 0, 0x04, 0x12, 0x78, 0xdb, 0,
    ];
    let s = file(&[(asc, &[frame, frame])]);
    let id = FrameId(2);
    let decoded = crate::playback().audio().decode_audio(&s, id).unwrap();
    assert_eq!(decoded.layout.speakers(), &[Speaker::Lfe, Speaker::Lfe2]);
    assert_eq!(decoded.samples.len(), 2 * 2048);
    let probe = decoded.probe.unwrap();
    assert!(probe.windows.is_empty());
    assert_eq!(
        probe.synthesis.as_ref().unwrap().transform,
        "Inverse MDCT, overlap-add and QMF upsampling"
    );
    let [first, second, a, b] = probe.regions.as_slice() else {
        panic!()
    };
    let base = (s.frame(id).unwrap().payload_range.start * 8) as u64;
    assert_eq!(first.sources[0].bits, base + 1..base + 45);
    assert_eq!(second.sources[0].bits, base + 45..base + 89);
    for (i, (core, output)) in [(first, a), (second, b)].into_iter().enumerate() {
        assert_eq!(core.series[0].values.len(), 768);
        assert!(
            core.fields
                .iter()
                .any(|(k, v)| *k == "QMF input" && v == "LFE core only")
        );
        assert_eq!(output.sources, core.sources);
        assert!(output.label.starts_with("Output PCM"));
        assert_eq!(output.samples, 0..2048);
        assert!(
            output.series[0]
                .values
                .iter()
                .eq(decoded.samples.iter().skip(i).step_by(2))
        );
    }
}

#[test]
fn a_leading_lfe_does_not_claim_the_following_sbr_data() {
    let asc = &[0xf9, 0x42, 0x01, 0x80, 0x10, 0xc4, 0x30, 0x08, 0x90];
    let frame = &[
        0xd2, 0, 0x41, 0x27, 0x8d, 0xb1, 0x40, 0x01, 0x04, 0x9e, 0x36, 0xd0, 0x40, 0, 0x32, 0x3a,
        0, 0xbb, 0x29, 0, 0x20,
    ];
    let s = file(&[(asc, &[frame])]);
    assert!(s.track_capabilities(TrackId(0)).unwrap().preview_compatible);
    let id = FrameId(1);
    let decoded = crate::playback().audio().decode_audio(&s, id).unwrap();
    assert_eq!(
        decoded.layout.speakers(),
        &[Speaker::Lfe, Speaker::FrontCenter]
    );
    let probe = decoded.probe.unwrap();
    let [lfe, center, grid, _, _, a, b] = probe.regions.as_slice() else {
        panic!()
    };
    let base = (s.frame(id).unwrap().payload_range.start * 8) as u64;
    assert_eq!(grid.sources[0].bits, base + 91..base + 163);
    assert_eq!(a.samples, 0..4096);
    assert_eq!(a.sources, lfe.sources);
    assert_eq!(
        b.sources,
        [center.sources[0].clone(), grid.sources[0].clone()]
    );
    assert!(
        lfe.fields
            .iter()
            .any(|(k, v)| *k == "QMF input" && v == "LFE core only")
    );
}

#[test]
fn leading_lfe_does_not_delay_or_exchange_the_held_stereo_pair() {
    // 4:1, two different FD gains, coupled conventional patches in an
    // HBE-enabled pair. The explicit layout puts the LFE before it.
    let mixed = &[
        0xd2, 0, 0x41, 0x27, 0x8d, 0xb0, 0x50, 0, 0x41, 0x27, 0x8d, 0xb4, 0xe0, 0x04, 0x12, 0x78,
        0xdb, 0x01, 0xc0, 0, 0xa4, 0, 0x06, 0x84, 0xb4, 0x01, 0xd9, 0x04, 0, 0x80, 0x80, 0,
    ];
    let stereo = &[
        0x85, 0, 0x04, 0x12, 0x78, 0xdb, 0x4e, 0, 0x41, 0x27, 0x8d, 0xb0, 0x1c, 0, 0x0a, 0x40, 0,
        0x68, 0x4b, 0x40, 0x1d, 0x90, 0x40, 0x08, 0x08, 0,
    ];
    let group = file(&[(
        &[0xf9, 0x42, 0x01, 0x80, 0x18, 0xc0, 0x11, 0x92, 0x44, 0x80],
        &[mixed, mixed],
    )]);
    let pair = file(&[(
        &[0xf9, 0x42, 0x01, 0x82, 0x04, 0x91, 0x20],
        &[stereo, stereo],
    )]);
    let mut a = UsacDecoder::default();
    let mut b = UsacDecoder::default();
    for id in [FrameId(1), FrameId(2)] {
        let all = a.decode_audio(&group, id).unwrap();
        let two = b.decode_audio(&pair, id).unwrap();
        assert_eq!(all.samples.len(), 3 * 4096);
        assert_eq!(two.samples.len(), 2 * 4096);
        for (actual, expected) in all
            .samples
            .as_chunks::<3>()
            .0
            .iter()
            .zip(two.samples.as_chunks::<2>().0)
        {
            assert_eq!(&actual[1..], expected);
        }
        let probe = all.probe.unwrap();
        let outputs = &probe.regions[probe.regions.len() - 3..];
        let base = |i| (group.frame(i).unwrap().payload_range.start * 8) as u64;
        assert_eq!(outputs[0].sources.len(), 1);
        assert_eq!(outputs[0].sources[0].bits, base(id) + 1..base(id) + 45);
        for output in &outputs[1..] {
            let sources = &output.sources;
            assert_eq!(sources.len(), if id == FrameId(1) { 1 } else { 2 });
            let extension = sources.last().unwrap();
            assert_eq!(extension.bits, base(id) + 137..base(id) + 249);
            if id == FrameId(2) {
                assert_eq!(sources[0].frame_id, FrameId(1));
                let start = base(FrameId(1));
                assert_eq!(sources[0].bits, start + 45..start + 137);
            }
        }
    }
}

// 24 kHz mono, four ACELP divisions, zero codebook addresses. Keeping
// the channel unaligned lets us add pre-roll or harmonic eSBR syntax.
enum AcelpStart {
    Initial,
    Continued,
    ShortFac,
}

fn zero_acelp(w: &mut MsbBitWriter, start: AcelpStart) {
    w.write_bits(10, 0x200).unwrap();
    w.write_bit(matches!(start, AcelpStart::Continued));
    w.write_bit(matches!(start, AcelpStart::ShortFac));
    w.write_bytes(&[0; 72]).unwrap();
    const ZERO_PAIR: u64 = 0b1111_110_110;
    w.write_bits(18, ZERO_PAIR).unwrap();
    if !matches!(start, AcelpStart::Continued) {
        w.write_bits(11, 1024 | ZERO_PAIR).unwrap();
    }
    w.write_bits(11, 1024 | ZERO_PAIR).unwrap();
    w.write_bits(5, 0b11000).unwrap();
    if matches!(start, AcelpStart::ShortFac) {
        w.write_bit(true);
        w.write_bits(15, 0).unwrap(); // gain and eight zero codebooks
    }
}

fn roll_header(children: &[&[u8]]) -> MsbBitWriter {
    // These fixtures use the single-octet length and unescaped count.
    assert!(children.len() <= 2);
    let mut w = MsbBitWriter::new();
    w.write_bit(true);
    w.write_bit(!children.is_empty());
    if !children.is_empty() {
        w.write_bit(false);
        let size = 1 + children.iter().map(|c| 2 + c.len()).sum::<usize>();
        w.write_bits(8, size as u64).unwrap();
        w.write_bits(8, children.len() as u64).unwrap();
        for child in children {
            w.write_bits(16, child.len() as u64).unwrap();
            w.write_bytes(child).unwrap();
        }
    }
    w
}

fn acelp_with_roll(child: Option<&[u8]>, continued: bool) -> Vec<u8> {
    let mut w = roll_header(child.as_slice());
    zero_acelp(
        &mut w,
        if continued {
            AcelpStart::Continued
        } else {
            AcelpStart::Initial
        },
    );
    w.into_vec()
}

#[test]
fn acelp_pre_roll_resets_unusable_syntax_and_preserves_continuous_prediction() {
    let asc = &[0xf9, 0x4c, 0x26, 0x21, 0x1c, 0xc0, 0];
    let first = acelp_with_roll(None, false);
    let next = acelp_with_roll(None, true);
    let entry = acelp_with_roll(Some(&first), true);
    let mut cursor = UsacDecoder::default();
    let plain = file(&[(asc, &[&first, &next, &next])]);
    let second = cursor.decode_audio(&plain, FrameId(2)).unwrap().samples;
    let third = cursor.decode_audio(&plain, FrameId(3)).unwrap().samples;

    // The last FD packet restores entropy but cannot repair a missing
    // overlap. Inheriting its mode would invalidate the outer LPD header.
    for prefix in [
        &[ROLL_MISSING, ROLL_FIRST][..],
        &[ROLL_MISSING],
        &[&[0xc0][..]],
    ] {
        let mut packets = prefix.to_vec();
        let id = FrameId(packets.len() as u32 + 1);
        packets.extend([entry.as_slice(), &next]);
        let s = file(&[(asc, &packets)]);
        assert_eq!(
            s.mp4_usac_pre_roll(id),
            Some(Mp4UsacPreRoll::Restart),
            "{:?}",
            s.diagnostics
        );
        for (index, expected) in [(id, &second), (FrameId(id.0 + 1), &third)] {
            let frame = s.frame(index).unwrap();
            assert!(!frame.is_corrupted && record_preview_compatible(&s, frame));
            let view = crate::audio::expanded_unit(&s, index);
            assert!(view.error_message.is_none(), "{:?}", view.error_message);
            assert!(view.tree.find_by_path("acelp_prediction[0]").is_some());
            let decoded = UsacDecoder::default().decode_audio(&s, index).unwrap();
            assert_eq!(&decoded.samples, expected);
        }
    }

    // Continuous ACELP is valid. The embedded FD child disagrees with
    // core_mode_last, so this sample is not a fallback for random access.
    let mut conflict = acelp_with_roll(Some(ROLL_FIRST), true);
    for crossfade in [false, true] {
        if crossfade {
            conflict[1] |= 1; // applyCrossfade at bit 15
        }
        let s = file(&[(asc, &[&first, &next, &conflict])]);
        assert!(s.mp4_usac_pre_roll(FrameId(3)).is_none());
        assert_eq!(
            UsacDecoder::default()
                .decode_audio(&s, FrameId(3))
                .unwrap()
                .samples,
            third
        );
        let cold = file(&[(asc, &[&conflict])]);
        assert!(cold.frame(FrameId(1)).unwrap().is_corrupted);
    }
}

#[test]
fn a_seek_replays_the_restart_before_a_later_optional_pre_roll() {
    let asc = &[0xf9, 0x4c, 0x26, 0x21, 0x1c, 0xc0, 0];
    let first = acelp_with_roll(None, false);
    let next = acelp_with_roll(None, true);
    let entry = acelp_with_roll(Some(&first), true);
    let mut changed = next.clone();
    // Gain bits 46..53 in the first subframe, different from the child.
    changed[6] = 17 << 3;
    let s = file(&[(asc, &[ROLL_MISSING, &entry, &changed, &entry, &next])]);
    assert_eq!(
        s.mp4_usac_pre_roll(FrameId(2)),
        Some(Mp4UsacPreRoll::Restart)
    );
    assert_eq!(
        s.mp4_usac_pre_roll(FrameId(4)),
        Some(Mp4UsacPreRoll::Fallback)
    );
    let mut cursor = UsacDecoder::default();
    for id in 2..=4 {
        cursor.decode_audio(&s, FrameId(id)).unwrap();
    }
    let continuous = cursor.decode_audio(&s, FrameId(5)).unwrap();
    let seek = UsacDecoder::default().decode_audio(&s, FrameId(5)).unwrap();
    assert!(
        seek.samples == continuous.samples,
        "the fallback discarded live filter memory"
    );
}

#[test]
fn an_unsupported_cold_pre_roll_retains_syntax_after_an_unusable_fd_run() {
    // At 48 kHz these ACELP packets are valid syntax outside the supported
    // pitch clock. The reset FD model cannot supply synthesis history.
    let first = acelp_with_roll(None, false);
    let next = acelp_with_roll(None, true);
    let entry = acelp_with_roll(Some(&first), true);
    let s = file(&[(PRE_ROLL, &[ROLL_MISSING, ROLL_FIRST, &entry, &next])]);
    assert_eq!(
        s.mp4_usac_pre_roll(FrameId(3)),
        Some(Mp4UsacPreRoll::SyntaxOnly)
    );
    for id in [FrameId(3), FrameId(4)] {
        let frame = s.frame(id).unwrap();
        assert!(!frame.is_corrupted, "{:?}", s.diagnostics);
        assert!(!record_preview_compatible(&s, frame));
        assert!(
            s.diagnostics
                .iter()
                .any(|d| d.frame_id == Some(id) && d.code == "MP4_UNSUPPORTED_USAC_SAMPLE")
        );
        let view = crate::audio::expanded_unit(&s, id);
        assert!(view.error_message.is_none(), "{:?}", view.error_message);
        assert!(view.tree.find_by_path("acelp_prediction[0]").is_some());
    }
    assert!(UsacDecoder::default().decode_audio(&s, FrameId(4)).is_err());
}

#[test]
fn acelp_uses_the_physical_fd_overlap_from_a_prior_packet_or_embedded_child() {
    let asc = &[0xf9, 0x4c, 0x26, 0x21, 0x1c, 0xc0, 0];
    let change = acelp_with_roll(None, false);
    let entry = acelp_with_roll(Some(ROLL_FIRST), false);
    let next = acelp_with_roll(None, true);
    let plain = file(&[(asc, &[ROLL_FIRST, &change, &next])]);
    let embedded = file(&[(asc, &[&entry, &next])]);
    assert_eq!(
        embedded.mp4_usac_pre_roll(FrameId(1)),
        Some(Mp4UsacPreRoll::Restart)
    );
    let mut samples = Vec::new();
    for (s, id, offset) in [(&plain, FrameId(2), 0), (&embedded, FrameId(1), 35)] {
        let mut d = UsacDecoder::default();
        let current = d.decode_audio(s, id).unwrap();
        let probe = current.probe.unwrap();
        assert!(probe.windows.is_empty());
        let region = &probe.regions[0];
        let [own, prior] = region.sources.as_slice() else {
            panic!()
        };
        assert_eq!(own.frame_id, id);
        assert_eq!(prior.frame_id, FrameId(1));
        let base = (s.frame(prior.frame_id).unwrap().payload_range.start * 8) as u64 + offset;
        assert_eq!(prior.bits, base + 2..base + 48);
        assert!(
            region
                .fields
                .iter()
                .any(|(key, value)| *key == "Previous core" && value == "Frequency domain")
        );
        let overlap = region.series.last().unwrap();
        assert_eq!(overlap.label, "Overlap entering ACELP");
        assert_eq!(overlap.values.len(), 512);
        assert!((overlap.values[0] - 1657.).abs() < 1.);
        assert_eq!(overlap.values[0], current.samples[0] * 32768.);
        let tail = d.decode_audio(s, FrameId(id.0 + 1)).unwrap();
        samples.push((current.samples, tail.samples));
    }
    assert_eq!(samples[0], samples[1]);
}

#[test]
fn a_short_fd_child_primes_the_short_acelp_correction() {
    let asc = &[0xf9, 0x4c, 0x26, 0x21, 0x1c, 0xc0, 0];
    let short = &[0x8a, 0x4a, 0x1f, 0xc0][..];
    let packet = |children: &[&[u8]]| {
        let mut w = roll_header(children);
        zero_acelp(&mut w, AcelpStart::ShortFac);
        w.into_vec()
    };
    let restart = file(&[(asc, &[&packet(&[short])])]);
    let plain = file(&[(asc, &[short, &packet(&[])])]);
    let decoded = UsacDecoder::default()
        .decode_audio(&restart, FrameId(1))
        .unwrap();
    assert_eq!(
        decoded.samples,
        UsacDecoder::default()
            .decode_audio(&plain, FrameId(2))
            .unwrap()
            .samples
    );
    let start = restart.frame(FrameId(1)).unwrap().payload_range.start as u64 * 8;
    assert_eq!(
        decoded.probe.unwrap().regions[0].sources[1].bits,
        start + 37..start + 62
    );
}

fn returning_fd(w: &mut MsbBitWriter) {
    // LONG_STOP with a nonzero FAC vector and gain 56.
    w.write_bits(46, 0xa4c0824f1b7).unwrap();
    w.write_bits(7, 56).unwrap();
    w.write_bits(10, 0b10_00000000).unwrap();
    w.write_bits(15, 0).unwrap();
}

#[test]
fn a_single_returning_channel_does_not_describe_the_whole_frame() {
    // Explicit front left and right positions, with two single-channel elements.
    let asc = &[0xf9, 0x4c, 0x46, 0x20, 0x10, 0x02, 0x20, 0];
    let mut first = MsbBitWriter::new();
    first.write_bit(true);
    zero_acelp(&mut first, AcelpStart::Initial);
    zero_acelp(&mut first, AcelpStart::Initial);
    let mut second = MsbBitWriter::new();
    second.write_bit(true);
    returning_fd(&mut second);
    zero_acelp(&mut second, AcelpStart::Continued);
    let session = file(&[(asc, &[&first.into_vec(), &second.into_vec()])]);
    let audio = UsacDecoder::default()
        .decode_audio(&session, FrameId(2))
        .unwrap();
    let probe = audio.probe.unwrap();
    assert_eq!(
        probe.synthesis.unwrap().transform,
        "Mixed core synthesis including ACELP to inverse MDCT transitions"
    );
    assert!(probe.windows.is_empty());
    assert_eq!(
        probe.regions[0].series.last().unwrap().label,
        "Transition core PCM"
    );
}

#[test]
fn active_tcx_does_not_hide_an_acelp_to_fd_transition() {
    let asc = &[0xf9, 0x4c, 0x46, 0x20, 0x10, 0x02, 0x20, 0];
    let mut first = MsbBitWriter::new();
    first.write_bit(true);
    zero_acelp(&mut first, AcelpStart::Initial);
    first.write_bits(46, 0x0a44_0824_f1b6).unwrap(); // LONG_START
    let mut second = MsbBitWriter::new();
    second.write_bit(true);
    returning_fd(&mut second);
    second.write_bits(56, 0x008c_8b08_601f_b7f6).unwrap();
    let s = file(&[(asc, &[&first.into_vec(), &second.into_vec()])]);
    let audio = UsacDecoder::default().decode_audio(&s, FrameId(2)).unwrap();
    let probe = audio.probe.unwrap();
    assert!(
        probe
            .synthesis
            .unwrap()
            .transform
            .contains("ACELP to inverse MDCT")
    );
    assert!(probe.regions[0].label.starts_with("USAC FD"));
    assert!(probe.regions[1].label.starts_with("USAC TCX"));
}

#[test]
fn sbr_summary_accounts_for_speech_and_transform_channels_together() {
    // Two single-channel elements with independent 2:1 SBR headers.
    let asc = &[
        0xf9, 0x46, 0x43, 0x60, 0x10, 0x02, 0x20, 0x16, 0x40, 0x0b, 0x20,
    ];
    let sbr = &[0x82, 0, 1, 0x91, 0xd0, 5, 0xd9, 0x48, 1];
    let mut w = MsbBitWriter::new();
    w.write_bit(true);
    zero_acelp(&mut w, AcelpStart::Initial);
    w.write_bytes(sbr).unwrap();
    w.write_bits(56, 0x008c_8b08_601f_b7f6).unwrap();
    w.write_bytes(sbr).unwrap();
    let s = file(&[(asc, &[&w.into_vec()])]);
    let audio = UsacDecoder::default().decode_audio(&s, FrameId(1)).unwrap();
    assert_eq!(audio.samples.len(), 2 * 2048);
    let probe = audio.probe.unwrap();
    assert!(probe.regions[0].label.starts_with("USAC ACELP"));
    assert!(probe.regions[1].label.starts_with("USAC TCX"));
    let description = probe.synthesis.unwrap().transform;
    assert!(
        description.contains("ACELP") && description.contains("TCX") && description.contains("QMF")
    );
}

#[test]
fn mixed_lpd_shows_separate_excitation_intervals_and_keeps_the_delayed_source() {
    let asc = &[0xf9, 0x4c, 0x26, 0x21, 0x1c, 0xc0, 0];
    let mut w = roll_header(&[]);
    // Short TCX, ACELP, short TCX, ACELP with three internal FACs.
    w.write_bit(true);
    w.write_bits(3, 0).unwrap();
    w.write_bits(5, 5).unwrap();
    w.write_bits(3, 4).unwrap();
    for i in 0..4 {
        if i > 0 {
            w.write_bits(10, 0b10_00000101).unwrap();
            w.write_bits(15, 0).unwrap();
        }
        if i % 2 == 1 {
            w.write_bytes(&[0; 18]).unwrap();
        } else {
            w.write_bits(3, 3).unwrap();
            w.write_bits(7, 82).unwrap();
            if i == 0 {
                w.write_bits(33, 0x01ed_a4d1).unwrap();
            } else {
                w.write_bits(20, 0x59bb).unwrap();
            }
        }
    }
    const ZERO_PAIR: u64 = 0b1111_110_110;
    w.write_bits(18, ZERO_PAIR).unwrap();
    for _ in 0..2 {
        w.write_bits(11, 1024 | ZERO_PAIR).unwrap();
    }
    w.write_bits(5, 0b11000).unwrap();
    let child = w.into_vec();
    let packet = |children: &[&[u8]]| {
        let mut w = roll_header(children);
        returning_fd(&mut w);
        w.into_vec()
    };
    let plain = file(&[(asc, &[&child, &packet(&[])])]);
    let wrapped = file(&[(asc, &[&packet(&[&child])])]);
    let mut d = UsacDecoder::default();
    let first = d.decode_audio(&plain, FrameId(1)).unwrap();
    let probe = first.probe.unwrap();
    assert!(probe.windows.is_empty());
    let core = &probe.regions[0];
    assert!(core.label.starts_with("USAC ACELP + TCX"));
    let [
        one,
        raw_a,
        enhanced_a,
        three,
        raw_b,
        enhanced_b,
        synthesis,
        pcm,
        _,
    ] = core.series.as_slice()
    else {
        panic!()
    };
    assert_eq!(one.label, "TCX 1 shaped spectrum");
    assert_eq!(three.label, "TCX 3 shaped spectrum");
    assert_eq!((one.values.len(), three.values.len()), (256, 256));
    for (series, start) in [
        (raw_a, 256),
        (enhanced_a, 256),
        (raw_b, 768),
        (enhanced_b, 768),
    ] {
        assert_eq!((series.first_index, series.values.len()), (start, 256));
    }
    assert_eq!(synthesis.values.len(), 1024);
    assert_eq!(pcm.values, first.samples);
    let next = d.decode_audio(&plain, FrameId(2)).unwrap();
    let embedded = UsacDecoder::default()
        .decode_audio(&wrapped, FrameId(1))
        .unwrap();
    assert_eq!(next.samples, embedded.samples);
    let probe = embedded.probe.unwrap();
    let core = &probe.regions[0];
    assert!(
        core.fields
            .iter()
            .any(|(key, v)| *key == "Previous core" && v == "ACELP")
    );
    let start = wrapped.frame(FrameId(1)).unwrap().payload_range.start as u64 * 8 + 35;
    assert_eq!(core.sources[1].bits.start, start + 2);
    assert_eq!(core.sources[1].frame_id, FrameId(1));
}

#[test]
fn tcx_seek_restores_transform_history_from_a_packet_or_embedded_pre_roll() {
    let asc = &[0xf9, 0x4c, 0x26, 0x21, 0x1c, 0xc0, 0];
    // TCX 1024, then two TCX 512 blocks. The independent outer AU
    // resets arithmetic coding, but it still needs the previous overlap.
    let mut w = roll_header(&[]);
    w.write_bits(56, 0x008c_8b08_601f_b7f6).unwrap();
    let first = w.into_vec();
    let packet = |children: &[&[u8]]| {
        let mut w = roll_header(children);
        w.write_bits(40, 0x008c_2b08_7610).unwrap();
        w.write_bits(33, 0x227f_b7f6).unwrap();
        w.into_vec()
    };
    let mut w = roll_header(&[]);
    w.write_bits(46, 0xa4c0824f1b6).unwrap(); // LONG_STOP without FAC
    let stop = w.into_vec();
    let change = packet(&[]);
    let entry = packet(&[&first]);
    let plain = file(&[(asc, &[&first, &change, &stop])]);
    let embedded = file(&[(asc, &[&entry, &stop])]);
    assert_eq!(
        embedded.mp4_usac_pre_roll(FrameId(1)),
        Some(Mp4UsacPreRoll::Restart)
    );
    let mut continuous = UsacDecoder::default();
    let mut expected = Vec::new();
    for id in 1..=3 {
        let pcm = continuous
            .decode_request(&plain, FrameId(id), AudioPurpose::Pcm, &mut || false)
            .unwrap();
        assert!(pcm.probe.is_none());
        expected.push(pcm.samples);
    }
    for (s, id, offset) in [(&plain, FrameId(2), 0), (&embedded, FrameId(1), 35)] {
        assert!(record_preview_compatible(s, s.frame(id).unwrap()));
        let mut d = UsacDecoder::default();
        let current = d.decode_audio(s, id).unwrap();
        assert_eq!(current.samples, expected[1]);
        let probe = current.probe.unwrap();
        assert!(probe.windows.is_empty());
        let [core] = probe.regions.as_slice() else {
            panic!()
        };
        assert!(core.label.starts_with("USAC TCX"));
        let [own, prior] = core.sources.as_slice() else {
            panic!()
        };
        assert_eq!(own.frame_id, id);
        assert_eq!(prior.frame_id, FrameId(1));
        let start = s.frame(prior.frame_id).unwrap().payload_range.start as u64 * 8 + offset;
        assert_eq!(prior.bits, start + 2..start + 58);
        let [a, b, synthesis, pcm] = core.series.as_slice() else {
            panic!()
        };
        assert_eq!(a.label, "TCX 1 shaped spectrum");
        assert_eq!(b.label, "TCX 2 shaped spectrum");
        assert_eq!(
            (a.values.len(), b.values.len(), synthesis.values.len()),
            (512, 512, 1024)
        );
        assert_eq!(pcm.values, current.samples);
        let next = d.decode_audio(s, FrameId(id.0 + 1)).unwrap();
        assert_eq!(next.samples, expected[2]);
        let stop_probe = next.probe.unwrap();
        assert_eq!(stop_probe.regions[0].sources.len(), 2);
        assert_eq!(
            stop_probe.synthesis.unwrap().transform,
            "TCX to inverse MDCT transition"
        );
    }
}

#[test]
fn switching_back_to_fd_recovers_speech_from_a_packet_or_a_physical_child() {
    let asc = &[0xf9, 0x4c, 0x26, 0x21, 0x1c, 0xc0, 0];
    let packet = |children: &[&[u8]]| {
        let mut w = roll_header(children);
        returning_fd(&mut w);
        w.into_vec()
    };
    let speech = acelp_with_roll(None, false);
    let change = packet(&[]);
    let entry = packet(&[&speech]);
    let cold = file(&[(asc, &[&change])]);
    let first = cold.frame(FrameId(1)).unwrap();
    // The decoder supports this tool, but a standalone FAC still needs
    // speech history. Do not turn that into an unsupported codec.
    assert!(!first.is_corrupted && record_preview_compatible(&cold, first));
    let DecodeError::DecoderFailed(failure) = UsacDecoder::default()
        .decode_audio(&cold, FrameId(1))
        .unwrap_err()
    else {
        panic!("expected missing speech history")
    };
    assert!(matches!(
        find_source::<codec_aac::decode::usac::DecodeError>(&failure),
        Some(codec_aac::decode::usac::DecodeError::MissingHistory { bit: 2 })
    ));
    let view = crate::audio::expanded_unit(&cold, FrameId(1));
    assert!(view.error_message.is_none());
    assert!(view.tree.find_by_path("fac_data.fac_gain").is_some());
    let plain = file(&[(asc, &[&speech, &change, ROLL_FIRST])]);
    let embedded = file(&[(asc, &[&entry, ROLL_FIRST])]);
    assert_eq!(
        embedded.mp4_usac_pre_roll(FrameId(1)),
        Some(Mp4UsacPreRoll::Restart)
    );
    let mut results = Vec::new();
    for (s, id, offset) in [(&plain, FrameId(2), 0), (&embedded, FrameId(1), 35)] {
        assert!(record_preview_compatible(s, s.frame(id).unwrap()));
        let mut d = UsacDecoder::default();
        let current = d.decode_audio(s, id).unwrap();
        let probe = current.probe.unwrap();
        assert!(probe.windows.is_empty());
        let core = &probe.regions[0];
        let [own, prior] = core.sources.as_slice() else {
            panic!()
        };
        assert_eq!(own.frame_id, id);
        assert_eq!(prior.frame_id, FrameId(1));
        let start = s.frame(prior.frame_id).unwrap().payload_range.start as u64 * 8 + offset;
        assert_eq!(prior.bits, start + 2..start + 635);
        let series = core.series.last().unwrap();
        assert_eq!(series.label, "Transition core PCM");
        assert_eq!(series.values, current.samples);
        let next = d.decode_audio(s, FrameId(id.0 + 1)).unwrap();
        assert!(!next.probe.unwrap().windows.is_empty());
        results.push((current.samples, next.samples));
    }
    assert_eq!(results[0], results[1]);
}

#[test]
fn acelp_switch_uses_live_fd_until_it_must_restart_inside_pre_roll() {
    let asc = &[0xf9, 0x4c, 0x26, 0x21, 0x1c, 0xc0, 0];
    let first = acelp_with_roll(None, false);
    let next = acelp_with_roll(None, true);
    let entry = acelp_with_roll(Some(EMPTY), false);
    let back = file(&[(asc, &[ROLL_FIRST, &first, ROLL_FIRST])]);
    for id in [FrameId(2), FrameId(3)] {
        assert!(record_preview_compatible(&back, back.frame(id).unwrap()));
    }
    let resumed = UsacDecoder::default()
        .decode_audio(&back, FrameId(3))
        .unwrap();
    assert!(resumed.probe.unwrap().windows.is_empty());
    let live = file(&[(asc, &[ROLL_FIRST, &entry, &next])]);
    let restart = file(&[(asc, &[&[0xc0], &entry, &next])]);
    let mut cursor = UsacDecoder::default();
    cursor.decode_audio(&live, FrameId(1)).unwrap();
    let hot = cursor.decode_audio(&live, FrameId(2)).unwrap();
    assert_eq!(
        live.mp4_usac_pre_roll(FrameId(2)),
        Some(Mp4UsacPreRoll::Fallback)
    );
    assert_eq!(
        restart.mp4_usac_pre_roll(FrameId(2)),
        Some(Mp4UsacPreRoll::Restart)
    );
    let cold = UsacDecoder::default()
        .decode_audio(&restart, FrameId(2))
        .unwrap();
    assert_ne!(hot.samples, cold.samples);
    assert_eq!(
        hot.probe.unwrap().regions[0].sources[1].frame_id,
        FrameId(1)
    );
    assert_eq!(
        cold.probe.unwrap().regions[0].sources[1].frame_id,
        FrameId(2)
    );
    assert_eq!(
        UsacDecoder::default()
            .decode_audio(&live, FrameId(2))
            .unwrap()
            .samples,
        hot.samples
    );

    let mut w = roll_header(&[ROLL_FIRST, &first]);
    zero_acelp(&mut w, AcelpStart::Continued);
    let embedded = file(&[(asc, &[&w.into_vec()])]);
    let primed = UsacDecoder::default()
        .decode_audio(&embedded, FrameId(1))
        .unwrap();
    assert_eq!(
        primed.samples,
        cursor.decode_audio(&live, FrameId(3)).unwrap().samples
    );
    let start = embedded.frame(FrameId(1)).unwrap().payload_range.start as u64 * 8;
    // Second child starts after 35 bits, six FD octets and the next length.
    assert_eq!(
        primed.probe.unwrap().regions[0].sources[1].bits,
        start + 101..start + 734
    );
}

const CONVENTIONAL_FD: &[u8] = &[
    0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x04, 0, 0x03, 0x23, 0xa0, 0x0b, 0xb2, 0x90, 0x02,
];

#[test]
fn conventional_sbr_keeps_the_predecessor_across_both_switches() {
    let asc = &[0xf9, 0x46, 0x23, 0x61, 0, 0x0b, 0x20];
    let packet = |core: fn(&mut MsbBitWriter)| {
        let mut w = MsbBitWriter::new();
        w.write_bit(true);
        core(&mut w);
        w.write_bytes(&[0x82, 0, 1, 0x91, 0xd0, 5, 0xd9, 0x48, 1])
            .unwrap();
        w.into_vec()
    };
    let speech = packet(|w| zero_acelp(w, AcelpStart::Initial));
    let back = packet(returning_fd);
    let s = file(&[(asc, &[CONVENTIONAL_FD, &speech, &back])]);
    for id in [FrameId(2), FrameId(3)] {
        let data = UsacDecoder::default().decode_audio(&s, id).unwrap();
        let probe = data.probe.unwrap();
        let sources = &probe.regions.last().unwrap().sources;
        assert_eq!(sources.len(), 3);
        assert_eq!(sources[0].frame_id, id);
        assert_eq!(sources[1].frame_id, FrameId(id.0 - 1));
        assert_eq!(sources[1].bits, probe.regions[0].sources[1].bits);
        assert_eq!(sources[2].bits, probe.regions[1].sources[0].bits);
    }
}

const HARMONIC_FD: &[u8] = &[
    0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x04, 0, 0, 0x64, 0x74, 0x01, 0x76, 0x52, 0, 0x40,
];

#[test]
fn harmonic_acelp_maps_a_delayed_predictor_once() {
    let asc = &[0xf9, 0x46, 0x23, 0x61, 0, 0x8b, 0x20];
    let [first, next, back] =
        [Some(AcelpStart::Initial), Some(AcelpStart::Continued), None].map(|start| {
            let mut w = MsbBitWriter::new();
            w.write_bit(true);
            if let Some(start) = start {
                zero_acelp(&mut w, start);
            } else {
                returning_fd(&mut w);
            }
            // Same harmonic extension as HARMONIC_FD.
            w.write_bit(true);
            w.write_bytes(&[0x04, 0, 0, 0x64, 0x74, 0x01, 0x76, 0x52, 0])
                .unwrap();
            w.write_bits(2, 1).unwrap();
            w.into_vec()
        });
    for (initial, current) in [
        (&first[..], &next),
        (HARMONIC_FD, &first),
        (&first[..], &back),
    ] {
        let s = file(&[(asc, &[initial, current])]);
        let mut cursor = UsacDecoder::default();
        for (id, count) in [(FrameId(1), 2), (FrameId(2), 3)] {
            let data = cursor.decode_audio(&s, id).unwrap();
            let probe = data.probe.unwrap();
            let output = probe.regions.last().unwrap();
            let sources = &output.sources;
            assert_eq!(sources.len(), count);
            if count == 3 {
                assert_eq!(sources[0].frame_id, FrameId(1));
                assert_eq!(sources[0].bits, probe.regions[0].sources[1].bits);
            }
            assert_eq!(sources[count - 2].bits, probe.regions[0].sources[0].bits);
            assert_eq!(sources[count - 1].bits, probe.regions[1].sources[0].bits);
        }
    }
}

#[test]
fn acelp_replay_keeps_predictor_sources_without_inventing_transform_windows() {
    // 24 kHz, 1024 samples, all codebook addresses zero. Both AUs set
    // the independence flag. Only the first starts with a fresh predictor.
    let asc = &[0xf9, 0x4c, 0x26, 0x21, 0, 0];
    let mut first = [0; 80];
    first[0] = 0xc0;
    first[74..79].copy_from_slice(&[7, 0xed, 0xfd, 0xbf, 0xb6]);
    let mut next = [0; 78];
    next[..2].copy_from_slice(&[0xc0, 0x10]);
    next[74..].copy_from_slice(&[7, 0xed, 0xfd, 0xb0]);
    let s = file(&[(asc, &[&first, &next])]);
    let caps = s.track_capabilities(TrackId(0)).unwrap();
    assert!(
        caps.preview_compatible && caps.syntax_inspectable,
        "{caps:?} {:?}",
        s.diagnostics
    );
    let mut cursor = crate::playback().audio();
    let selected = cursor.decode_audio(&s, FrameId(2)).unwrap();
    assert_eq!(
        (selected.sample_rate, selected.samples.len()),
        (24_000, 1024)
    );
    // FDK AAC 2.0.3, no limiter or DRC.
    for (&value, expected) in selected.samples.iter().zip([7., 14., 18., 20., 14., 7.]) {
        assert!((value * 32768. - expected).abs() < 1.);
    }
    let probe = selected.probe.as_ref().unwrap();
    let [core] = probe.regions.as_slice() else {
        panic!()
    };
    assert!(probe.windows.is_empty());
    assert!(core.label.starts_with("USAC ACELP"));
    assert_eq!(core.series.len(), 4);
    assert_eq!(core.series[3].values, selected.samples);
    assert_eq!(core.sources.len(), 2);
    for (source, id, end) in [
        (&core.sources[0], FrameId(2), 623),
        (&core.sources[1], FrameId(1), 634),
    ] {
        let start = s.frame(id).unwrap().payload_range.start as u64 * 8;
        assert_eq!(source.frame_id, id);
        assert_eq!(source.bits, start + 1..start + end);
    }
    let cold = cursor
        .decode_request(&s, FrameId(1), AudioPurpose::Pcm, &mut || false)
        .unwrap();
    assert!(cold.probe.is_none());
    assert!(cold.samples[..512].iter().all(|&v| v == 0.));
    let selected_first = cursor.decode_audio(&s, FrameId(1)).unwrap();
    assert_eq!(selected_first.samples, cold.samples);
    let probe = selected_first.probe.unwrap();
    let initial = &probe.regions[0];
    assert_eq!(initial.sources.len(), 1);
    assert!(
        !initial
            .fields
            .iter()
            .any(|(field, _)| *field == "Previous core")
    );
    assert_eq!(
        initial.series.last().unwrap().label,
        "Overlap entering ACELP"
    );
    assert_eq!(
        cursor.decode_audio(&s, FrameId(2)).unwrap().samples,
        selected.samples
    );

    let missing = file(&[(asc, &[&next])]);
    assert!(matches!(
        UsacDecoder::default().decode_audio(&missing, FrameId(1)),
        Err(DecodeError::DecoderFailed(_))
    ));
    let unsupported = file(&[(MONO, &[&first])]);
    let caps = unsupported.track_capabilities(TrackId(0)).unwrap();
    assert!(caps.syntax_inspectable && !caps.preview_compatible);
    assert!(!unsupported.frame(FrameId(1)).unwrap().is_corrupted);
    let err = UsacDecoder::default()
        .decode_audio(&unsupported, FrameId(1))
        .unwrap_err();
    assert!(
        matches!(err,DecodeError::UnsupportedTrack(ref failure) if matches!(find_source::<SynthesisLimit>(failure),Some(SynthesisLimit::Unsupported {bit:1,tool:UnsupportedTool::LpdRate})))
    );
}

#[test]
fn sbr_replay_maps_full_rate_samples_without_half_rate_window_ownership() {
    let asc = &[0xf9, 0x46, 0x23, 0x61, 0, 0x0b, 0x20];
    // Zero-band FD, conventional 2:1 SBR with three added tones.
    let start = &[
        0x80, 0, 0x04, 0x10, 0, 0x28, 0x8e, 0x80, 0x2e, 0xca, 0x40, 0x08,
    ][..];
    let reuse = &[0, 0, 0, 0x18, 0, 0, 0, 0, 0, 0][..];
    let s = file(&[(asc, &[start, reuse])]);
    let caps = s.track_capabilities(TrackId(0)).unwrap();
    assert!(caps.preview_compatible && caps.syntax_inspectable);
    let mut cursor = crate::playback().audio();
    let second = cursor.decode_audio(&s, FrameId(2)).unwrap();
    let first = cursor
        .decode_request(&s, FrameId(1), AudioPurpose::Pcm, &mut || false)
        .unwrap();
    assert!(first.probe.is_none());
    assert_eq!((first.sample_rate, first.samples.len()), (48_000, 2048));
    assert!((first.samples[1477] * 32768. + 796.).abs() < 1.);
    let continued = cursor.decode_audio(&s, FrameId(2)).unwrap();
    assert_eq!(continued.samples, second.samples);
    assert_eq!(second.samples.len(), 2048);
    assert!((second.samples[1384] * 32768. - 999.).abs() < 1.);
    let id = FrameId(2);
    let base = (s.frame(id).unwrap().payload_range.start * 8) as u64;
    let probe = second.probe.as_ref().unwrap();
    assert!(probe.windows.is_empty());
    let [core, grid, tones, envelope, output] = probe.regions.as_slice() else {
        panic!("expected core, grid, tones, envelope and output");
    };
    assert_eq!(core.series[0].values.len(), 1024);
    assert_eq!(core.sources[0].bits, base + 1..base + 22);
    assert_eq!(grid.sources[0].bits, base + 22..base + 79);
    assert_eq!(grid.series[0].values[0], 4875.);
    assert_eq!(grid.sources, tones.sources);
    assert_eq!(grid.sources, envelope.sources);
    assert_eq!(envelope.samples, 0..2048);
    assert_eq!(
        output.sources,
        [core.sources[0].clone(), grid.sources[0].clone()]
    );
    assert_eq!(output.series[0].values, second.samples);
    assert!(
        probe
            .regions
            .iter()
            .all(|r| r.sources.iter().all(|o| o.frame_id == id))
    );
    assert!(
        second
            .analysis()
            .region_page(Some(0), Some(1384), 0, 4)
            .window
            .is_none()
    );
}

const DELAYED_ASC: &[u8] = &[0xf9, 0x46, 0x23, 0x61, 0x1c, 0xc0, 0x08, 0xb2, 0];
const DELAYED_START: &[u8] = &[
    0x8a, 0x40, 0x08, 0x24, 0xf1, 0xb6, 0x83, 0, 0, 0xc8, 0xe8, 0x02, 0xec, 0xa4, 0, 0x80,
];

#[test]
fn delayed_analysis_maps_the_held_core_and_current_extension_to_their_owners() {
    let asc = DELAYED_ASC;
    let start = DELAYED_START;
    let next = &[0x0a, 0x40, 0x0b, 0xe8, 0xb8, 0x87, 0, 0, 0, 0, 0, 0];
    let ipf = &[
        0x42, 0x60, 0x20, 0x02, 0x11, 0x48, 0x01, 0x04, 0x9e, 0x36, 0xd0, 0x60, 0, 0x19, 0x1d, 0,
        0x5d, 0x94, 0x80, 0x10, 0x05, 0x20, 0x05, 0xf4, 0x5c, 0x43, 0x80, 0, 0, 0, 0, 0,
    ];
    let session = file(&[(asc, &[start, next])]);
    let embedded = file(&[(asc, &[ipf])]);
    let mut cursor = crate::playback().audio();
    let first = cursor.decode_audio(&session, FrameId(1)).unwrap();
    let first_probe = first.probe.as_ref().unwrap();
    let timing = |probe: &analyzer_playback::AudioProbe, value: &str| {
        let fields = &probe.regions[0].fields;
        assert!(fields.iter().any(|(k, v)| *k == "QMF input" && v == value));
        assert!(
            fields
                .iter()
                .any(|(k, v)| *k == "Current core" && v == "Held for the next frame")
        );
    };
    timing(first_probe, "Startup silence");
    let first_output = first_probe.regions.last().unwrap();
    assert_eq!(first_output.sources.len(), 1);
    let base =
        |s: &AnalysisSession, id| (s.frame(FrameId(id)).unwrap().payload_range.start * 8) as u64;
    let a = base(&session, 1);
    assert_eq!(first_output.sources[0].bits, a + 48..a + 121);
    assert!(first_probe.windows.is_empty());
    let primed = cursor.decode_audio(&embedded, FrameId(1)).unwrap();
    let b = base(&embedded, 1);
    let data = primed.probe.as_ref().unwrap();
    timing(data, "Embedded pre-roll");
    let [child, extension] = data.regions.last().unwrap().sources.as_slice() else {
        panic!()
    };
    assert_eq!(child.frame_id, FrameId(1));
    assert_eq!(child.bits, b + 37..b + 83);
    assert_eq!(extension.bits, b + 200..b + 254);
    assert_eq!(data.regions[0].sources[0].bits, b + 163..b + 200);
    for purpose in [AudioPurpose::Pcm, AudioPurpose::Verify] {
        let mut run = UsacDecoder::default();
        let plain = run
            .decode_request(&session, FrameId(1), purpose, &mut || false)
            .unwrap();
        assert!(plain.probe.is_none());
        assert_eq!(plain.samples, first.samples);
        let second = run.decode_audio(&session, FrameId(2)).unwrap();
        assert_eq!(second.samples, primed.samples);
        let c = base(&session, 2);
        let measured = second.probe.as_ref().unwrap();
        timing(measured, "Previous access unit");
        let output = measured.regions.last().unwrap();
        let [previous, current] = output.sources.as_slice() else {
            panic!()
        };
        assert_eq!(previous.frame_id, FrameId(1));
        assert_eq!(previous.bits, a + 2..a + 48);
        assert_eq!(current.frame_id, FrameId(2));
        assert_eq!(current.bits, c + 39..c + 93);
        assert_eq!(output.series[0].values, second.samples);
        assert_eq!(measured.regions[0].sources[0].bits, c + 2..c + 39);
    }
}

#[test]
fn replay_recovers_the_delayed_core_from_the_last_embedded_unit() {
    let harmonic = &[
        0x8a, 0x40, 0x08, 0x24, 0xf1, 0xb6, 0x82, 0, 0, 0x32, 0x3a, 0, 0xbb, 0x29, 0, 0x20,
    ];
    // Two embedded copies of DELAYED_START followed by an independent core.
    let entry = &[
        0xc4, 0xa0, 0x40, 0x02, 0x11, 0x48, 0x01, 0x04, 0x9e, 0x36, 0xd0, 0x60, 0, 0x19, 0x1d, 0,
        0x5d, 0x94, 0x80, 0x10, 0, 0x02, 0x11, 0x48, 0x01, 0x04, 0x9e, 0x36, 0xd0, 0x60, 0, 0x19,
        0x1d, 0, 0x5d, 0x94, 0x80, 0x10, 0x05, 0x20, 0x04, 0x12, 0x78, 0xdb, 0x41, 0x80, 0, 0x64,
        0x74, 0x01, 0x76, 0x52, 0, 0x40,
    ];
    let truncated = &harmonic[..harmonic.len() - 2];
    let session = file(&[(DELAYED_ASC, &[DELAYED_START, truncated, entry])]);
    let failed = session.frame(FrameId(2)).unwrap();
    assert!(failed.is_corrupted, "{:?}", session.diagnostics);
    assert!(
        UsacDecoder::default()
            .decode_audio(&session, failed.id)
            .is_err()
    );
    let id = FrameId(3);
    let frame = session.frame(id).unwrap();
    assert!(record_preview_compatible(&session, frame));
    assert!(session.mp4_usac_pre_roll(id).is_some());
    let mut run = UsacDecoder::default();
    run.decode_audio(&session, FrameId(1)).unwrap();
    let recovered = run.decode_audio(&session, id).unwrap();
    let cold = UsacDecoder::default().decode_audio(&session, id).unwrap();
    assert_eq!(recovered.samples, cold.samples);
    // FDK AAC 2.0.3 with both pre-roll units present.
    assert!((cold.samples[1477] * 32768. - 1097.).abs() < 1.2);
    let probe = recovered.probe.unwrap();
    let [previous, current] = probe.regions.last().unwrap().sources.as_slice() else {
        panic!()
    };
    let base = (frame.payload_range.start * 8) as u64;
    assert_eq!(previous.frame_id, id);
    assert_eq!(previous.bits, base + 181..base + 227);
    assert_eq!(current.frame_id, id);
    assert_eq!(current.bits, base + 353..base + 426);
    assert_eq!(probe.regions[0].sources[0].bits, base + 307..base + 353);
}

#[test]
fn a_seventh_quad_rate_patch_preserves_syntax_and_disables_preview() {
    use yams_diagnostics::Diagnostic;

    let asc = &[0xf9, 0x46, 0x23, 0x81, 0, 0x0f, 0xa0];
    let au = &[0x80, 0, 0x04, 0x10, 0, 0x02, 0xd0, 0, 0, 0x58, 0];
    let s = file(&[(asc, &[au])]);
    let id = FrameId(1);
    let frame = s.frame(id).unwrap();
    assert!(!frame.is_corrupted, "{:?}", s.diagnostics);
    let caps = s.track_capabilities(TrackId(0)).unwrap();
    assert!(!caps.preview_compatible && caps.syntax_inspectable);
    assert!(!record_preview_compatible(&s, frame));
    assert_eq!(
        s.diagnostics
            .iter()
            .filter(|d| d.code == "MP4_UNSUPPORTED_USAC_SAMPLE")
            .count(),
        1
    );
    let view = crate::audio::expanded_unit(&s, id);
    assert!(view.tree.diagnostics.is_empty());
    assert!(view.tree.find_by_path("sbr_sinusoidal_coding[0]").is_some());
    assert!(view.tree.find_by_path("coded_data").is_none());

    let mut decoder = UsacDecoder::default();
    let error = decoder.decode_audio(&s, id).unwrap_err();
    let DecodeError::UnsupportedTrack(failure) = error else {
        panic!("{error:?}");
    };
    assert_eq!(failure.frame_id(), id);
    assert_eq!(failure.stage(), "usac.decode");
    assert_eq!(
        failure.diagnostic().unwrap().code(),
        "aac.usac.sbr_patch_limit"
    );
    assert_eq!(
        find_source::<SynthesisLimit>(&failure),
        Some(&SynthesisLimit::Unsupported {
            bit: 21,
            tool: UnsupportedTool::SbrPatchCount { limit: 6 }
        })
    );
    assert!(decoder.active.is_none());
}

#[test]
fn pvc_evidence_follows_reused_ids_and_the_output_clock() {
    let first = &[
        0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x05, 0x80, 0, 0x09, 0xa8, 0x08, 0x62, 0, 0xc0,
    ][..];
    let reuse = &[
        0x14, 0x80, 0x17, 0xd1, 0x71, 0, 0, 0x2a, 0x02, 0x18, 0x80, 0x30,
    ][..];
    for (asc, step) in [
        (&[0xf9, 0x46, 0x23, 0x61, 0, 0x2b, 0x20][..], 2),
        (&[0xf9, 0x46, 0x23, 0x41, 0, 0x2b, 0x20], 2),
        (&[0xf9, 0x42, 0x21, 0x81, 0, 0x31, 0x20], 4),
    ] {
        let s = file(&[(asc, &[first, reuse])]);
        let caps = s.track_capabilities(TrackId(0)).unwrap();
        assert!(
            caps.preview_compatible && caps.syntax_inspectable,
            "{:?}",
            s.diagnostics
        );
        let mut cursor = crate::playback().audio();
        let id = FrameId(2);
        let cold = cursor.decode_audio(&s, id).unwrap();
        cursor.decode_audio(&s, FrameId(1)).unwrap();
        let next = cursor.decode_audio(&s, id).unwrap();
        assert_eq!(cold.samples, next.samples);
        assert_eq!(next.samples.len(), step * 16 * 64);
        let probe = next.probe.unwrap();
        let rows = probe
            .regions
            .iter()
            .filter(|region| region.series.iter().any(|s| s.label == "Envelope energy"))
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), 16);
        for (i, row) in rows.into_iter().enumerate() {
            assert_eq!(row.samples, i * step * 64..(i + 1) * step * 64);
            assert_eq!(row.sources[0].frame_id, id);
            for field in [
                ("Resolution", "QMF"),
                ("PVC mode", "2"),
                ("pvcID", "19"),
                ("Smoothing slots", "12"),
            ] {
                assert!(
                    row.fields
                        .iter()
                        .any(|(k, v)| *k == field.0 && v == field.1)
                );
            }
            let series = &row.series;
            assert_eq!(series[0].values.len(), series[1].values.len());
            assert!(
                series[1]
                    .values
                    .iter()
                    .zip(&series[2].values)
                    .all(|(&a, &b)| a + next.sample_rate as f32 / 128.0 == b)
            );
            assert_eq!(series[3].values[0], if i < 8 { 0.0625 } else { 16. });
        }
    }
}

#[test]
fn a_conventional_sbr_tail_precedes_the_first_pvc_probe_region() {
    // FIXVAR ends at slot 19, PVC changes the noise floor at slot 8.
    let ordinary = [
        0x94, 0x80, 0x10, 0x49, 0xe3, 0x6c, 0x01, 0x70, 0, 0x18, 0, 0x01, 0xc6, 0, 0x04,
    ]
    .as_slice();
    let pvc = [
        0x14, 0x80, 0x17, 0xd1, 0x72, 0x82, 0x80, 0, 0x02, 0x6a, 0x02, 0x18, 0x80, 0x39, 0x40,
    ]
    .as_slice();
    for (asc, step) in [
        ([0xf9, 0x46, 0x23, 0x61, 0, 0x2b, 0x20].as_slice(), 2),
        (&[0xf9, 0x46, 0x23, 0x41, 0, 0x2b, 0x20], 2),
        (&[0xf9, 0x42, 0x21, 0x81, 0, 0x31, 0x20], 4),
    ] {
        let s = file(&[(asc, &[ordinary, pvc])]);
        let mut decoder = UsacDecoder::default();
        let id = FrameId(2);
        let cold = decoder.decode_audio(&s, id).unwrap();
        decoder.decode_audio(&s, FrameId(1)).unwrap();
        let sequential = decoder.decode_audio(&s, id).unwrap();
        assert_eq!(sequential.samples, cold.samples);
        let probe = cold.probe.unwrap();
        let rows: Vec<_> = probe
            .regions
            .iter()
            .filter(|r| r.series.iter().any(|s| s.label == "Envelope energy"))
            .collect();
        assert_eq!(rows.len(), 13);
        for (slot, row) in (3..16).zip(rows) {
            assert_eq!(row.samples, slot * step * 64..(slot + 1) * step * 64);
            assert_eq!(row.sources[0].frame_id, id);
            assert_eq!(row.series[3].values[0], if slot < 8 { 0.0625 } else { 16. });
        }
    }
}

#[test]
fn active_pvc_mode_uses_the_in_band_frequency_table() {
    let asc = &[0xf9, 0x46, 0x23, 0x61, 0, 0x3b, 0x60];
    let au = &[0x80, 0, 0x04, 0x13, 0x6e, 0x70, 0x02, 0x43, 0x76, 0xb8];
    let s = file(&[(asc, &[au])]);
    let id = FrameId(1);
    assert!(record_preview_compatible(&s, s.frame(id).unwrap()));
    let view = crate::audio::expanded_unit(&s, id);
    assert!(view.tree.find_by_path("sbr_info.bs_pvc_mode").is_some());
    assert!(view.tree.find_by_path("sbr_header.bs_start_freq").is_some());
    let decoded = UsacDecoder::default().decode_audio(&s, id).unwrap();
    assert_eq!(decoded.samples.len(), 2048);
}

#[test]
fn pvc_overlap_tracks_the_crossover_and_both_physical_inputs() {
    // A three-slot overhang followed by a one-band crossover increase.
    let first = &[0x80, 0, 0x04, 0x16, 0x30, 0, 0x09, 0x90, 0x2c, 0];
    let second = &[0, 0, 0x02, 0x8a, 0xa0, 0, 0x08, 0x98, 0x50];
    for (asc, rate) in [
        ([0xf9, 0x46, 0x23, 0x61, 0, 0x2b, 0x20].as_slice(), 2),
        (&[0xf9, 0x46, 0x23, 0x41, 0, 0x2b, 0x20], 2),
        (&[0xf9, 0x42, 0x21, 0x81, 0, 0x31, 0x20], 4),
    ] {
        let s = file(&[(asc, &[first, second])]);
        let mut decoder = UsacDecoder::default();
        let id = FrameId(2);
        let seek = decoder.decode_audio(&s, id).unwrap();
        decoder
            .decode_request(&s, FrameId(1), AudioPurpose::Pcm, &mut || false)
            .unwrap();
        let frame = decoder.decode_audio(&s, id).unwrap();
        assert_eq!(frame.samples, seek.samples);
        let probe = frame.probe.unwrap();
        let [_, prior, current] = probe.regions.last().unwrap().sources.as_slice() else {
            panic!()
        };
        let base = |f| (s.frame(f).unwrap().payload_range.start * 8) as u64;
        assert_eq!(prior.frame_id, FrameId(1));
        assert_eq!(prior.bits, base(FrameId(1)) + 21..base(FrameId(1)) + 74);
        assert_eq!(current.frame_id, id);
        assert_eq!(current.bits, base(id) + 22..base(id) + 72);
        let overlap = probe
            .regions
            .iter()
            .find(|r| r.label.starts_with("SBR PVC overlap"))
            .unwrap();
        let end = 3 * rate * 64;
        assert_eq!(overlap.samples, 0..end);
        assert_eq!(overlap.sources, std::slice::from_ref(prior));
        let rows: Vec<_> = probe
            .regions
            .iter()
            .filter(|r| r.series.iter().any(|s| s.label == "Envelope energy"))
            .collect();
        assert_eq!(rows.len(), 16);
        for row in &rows[..3] {
            assert_eq!(row.sources, [current.clone(), prior.clone()]);
            assert_eq!(row.series[3].values, [0.03125; 4]);
        }
        assert_eq!(rows[3].samples.start, end);
        assert_eq!(rows[3].sources, std::slice::from_ref(current));
        assert_eq!(rows[3].series[3].values, [1.; 3]);
        assert!(rows[2].series[0].values.len() > rows[3].series[0].values.len());
        assert!(rows[2].series[1].values[0] < rows[3].series[1].values[0]);
    }
}

#[test]
fn switching_off_pvc_exposes_the_low_band_interval_before_the_new_grid() {
    let asc = &[0xf9, 0x46, 0x23, 0x61, 0, 0x2b, 0x20];
    let first = &[0x80, 0, 0x04, 0x16, 0x30, 0, 0x09, 0x90, 0x2c, 0];
    let second = &[0, 0, 0x02, 0, 0xb0, 0, 0x07, 0x80, 0, 0x70];
    let s = file(&[(asc, &[first, second])]);
    let frame = UsacDecoder::default().decode_audio(&s, FrameId(2)).unwrap();
    let probe = frame.probe.unwrap();
    let [_, grid, overlap, harmonics, envelope, output] = probe.regions.as_slice() else {
        panic!()
    };
    let [_, prior, current] = output.sources.as_slice() else {
        panic!()
    };
    assert_eq!(prior.frame_id, FrameId(1));
    assert_eq!(current.frame_id, FrameId(2));
    assert_eq!(overlap.samples, 0..384);
    assert_eq!(overlap.sources, std::slice::from_ref(prior));
    assert!(overlap.series.is_empty());
    assert!(
        overlap
            .fields
            .iter()
            .any(|(k, v)| *k == "QMF input" && v == "Low bands only")
    );
    for active in [grid, harmonics, envelope] {
        assert_eq!(active.samples, 384..2048);
        assert_eq!(active.sources, std::slice::from_ref(current));
    }
}

#[test]
fn embedded_pvc_overlap_keeps_both_ranges_in_the_selected_access_unit() {
    let asc = &[0xf9, 0x46, 0x23, 0x61, 0x1c, 0xc0, 0x02, 0xb2, 0];
    // One ten-byte pre-roll frame at bit 35 and the outer core at bit 115.
    let entry = &[
        0x41, 0xa0, 0x20, 0x01, 0x50, 0, 0, 0x41, 0x63, 0, 0, 0x99, 0x02, 0xc0, 0, 0, 0, 0xa0,
        0xa8, 0, 0, 0x89, 0x82, 0x80,
    ];
    let s = file(&[(asc, &[entry])]);
    let id = FrameId(1);
    let output = UsacDecoder::default().decode_audio(&s, id).unwrap();
    let probe = output.probe.unwrap();
    let [core, prior, current] = probe.regions.last().unwrap().sources.as_slice() else {
        panic!()
    };
    let base = (s.frame(id).unwrap().payload_range.start * 8) as u64;
    assert_eq!(
        (core.frame_id, prior.frame_id, current.frame_id),
        (id, id, id)
    );
    assert_eq!(prior.bits, base + 57..base + 110);
    assert_eq!(current.bits, base + 136..base + 190);
    let regular = file(&[(
        &[0xf9, 0x46, 0x23, 0x61, 0, 0x2b, 0x20],
        &[
            &[0x80, 0, 0x04, 0x16, 0x30, 0, 0x09, 0x90, 0x2c, 0],
            &[0, 0, 0x02, 0x82, 0xa0, 0, 0x02, 0x26, 0x0a, 0],
        ],
    )]);
    assert_eq!(
        output.samples,
        UsacDecoder::default()
            .decode_audio(&regular, FrameId(2))
            .unwrap()
            .samples
    );
}

#[test]
fn harmonic_admission_distinguishes_a_known_limit_from_missing_history() {
    // Neither clock alone rules out harmonic synthesis. A dependent
    // sample may still need the grid inherited from its predecessor.
    let dependent = &[0; 12][..];
    let quad = &[0xf9, 0x42, 0x01, 0x81, 0, 0x91, 0x20];
    let dual = &[0xf9, 0x46, 0x03, 0x61, 0, 0x8b, 0x20];
    // At 32 kHz the 12..49 grid needs more than four times k_x.
    let wide = &[0xf9, 0x4a, 0x05, 0x61, 0, 0x83, 0];
    let start = &[0x80, 0, 0x04, 0x10, 0, 0x02, 0x80, 0, 0x10, 0];
    for (asc, sample, limited) in [
        (quad.as_slice(), dependent, false),
        (dual.as_slice(), dependent, false),
        (wide.as_slice(), start.as_slice(), true),
        // A 4:1 grid ending at 56 exceeds 6*k_x for k_x=9.
        (
            &[0xf9, 0x42, 0x01, 0x81, 0, 0x8d, 0x80],
            &[
                0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x04, 0xb0, 0, 0, 0x50, 0, 0x02, 0,
            ],
            true,
        ),
    ] {
        let s = file(&[(asc, &[sample])]);
        let id = FrameId(1);
        let frame = s.frame(id).unwrap();
        assert!(!frame.is_corrupted, "{:?}", s.diagnostics);
        assert_eq!(
            record_preview_compatible(&s, frame),
            !limited,
            "{asc:?} {:?}",
            s.diagnostics
        );
        assert_eq!(
            s.diagnostics
                .iter()
                .any(|d| d.code == "MP4_UNSUPPORTED_USAC_SAMPLE"),
            limited
        );
        let tree = crate::audio::expanded_unit(&s, id);
        assert!(
            tree.tree
                .find_by_path("patching[0].sbr_patching_mode")
                .is_some()
        );
        if limited {
            let mut decoder = UsacDecoder::default();
            let error = decoder.decode_audio(&s, id).unwrap_err();
            let DecodeError::UnsupportedTrack(failure) = error else {
                panic!("{error:?}");
            };
            assert!(matches!(
                find_source::<SynthesisLimit>(&failure),
                Some(SynthesisLimit::Unsupported {
                    tool: UnsupportedTool::HarmonicSbr,
                    ..
                })
            ));
        }
    }
}

#[test]
fn active_harmonic_sbr_maps_the_current_analysis_and_the_delayed_low_bands() {
    let asc = &[0xf9, 0x46, 0x23, 0x61, 0, 0x8b, 0x20];
    let sample = HARMONIC_FD;
    let s = file(&[(asc, &[sample, sample])]);
    let caps = s.track_capabilities(TrackId(0)).unwrap();
    assert!(
        caps.preview_compatible && caps.syntax_inspectable,
        "{:?}",
        s.diagnostics
    );
    let mut decoder = UsacDecoder::default();
    for id in [FrameId(1), FrameId(2)] {
        let frame = s.frame(id).unwrap();
        assert!(!frame.is_corrupted);
        assert!(record_preview_compatible(&s, frame));
        let tree = crate::audio::expanded_unit(&s, id);
        assert!(
            tree.tree
                .find_by_path("patching[0].sbr_patching_mode")
                .is_some()
        );
        let result = decoder.decode_audio(&s, id).unwrap();
        let probe = result.probe.unwrap();
        let grid = &probe.regions[1];
        assert!(
            grid.fields
                .iter()
                .any(|(name, value)| *name == "Transposition" && value == "QMF harmonic")
        );
        assert!(
            grid.series
                .iter()
                .any(|v| v.label == "Harmonic patch borders")
        );
        let pcm = probe.regions.last().unwrap();
        let sources = &pcm.sources;
        let base = |i| (s.frame(i).unwrap().payload_range.start * 8) as u64;
        if id == FrameId(1) {
            assert_eq!(sources.len(), 2);
        } else {
            assert_eq!(sources.len(), 3);
            let start = base(FrameId(1));
            assert_eq!(sources[0].bits, start + 1..start + 47);
        }
        let offset = base(id);
        assert_eq!(sources[sources.len() - 2].bits, offset + 1..offset + 47);
        assert_eq!(sources.last().unwrap().bits, grid.sources[0].bits);
    }
}

#[test]
fn a_variable_pvc_border_is_decodable_and_a_missing_header_needs_history() {
    let asc = &[0xf9, 0x46, 0x23, 0x61, 0, 0x2b, 0x20];
    let s = file(&[(
        asc,
        &[
            &[
                0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x03, 0x8c, 0, 0x08, 0x67, 0x04, 0x18, 0, 0x4c,
                0x40,
            ],
            &[
                0x14, 0x80, 0x17, 0xd1, 0x70, 0xa0, 0, 0x27, 0x04, 0x18, 0, 0x40,
            ],
        ],
    )]);
    assert!(s.track_capabilities(TrackId(0)).unwrap().preview_compatible);
    let mut decoder = UsacDecoder::default();
    let one = decoder.decode_audio(&s, FrameId(1)).unwrap();
    let two = decoder.decode_audio(&s, FrameId(2)).unwrap();
    assert_eq!((one.samples.len(), two.samples.len()), (2048, 2048));
    // Explicit info and timing survive inspection without an inherited header.
    let s = file(&[(
        asc,
        &[&[0, 0, 0x02, 0x82, 0x0a, 0, 0x04, 0x33, 0x8c, 0, 0x20]],
    )]);
    let id = FrameId(1);
    let view = crate::audio::expanded_unit(&s, id);
    assert!(
        view.tree
            .find_by_path("sbr_grid[0].bs_var_len_hf")
            .is_some()
    );
    assert!(
        !s.diagnostics
            .iter()
            .any(|d| d.code == "MP4_UNSUPPORTED_USAC_SAMPLE")
    );
    let err = decoder.decode_audio(&s, id).unwrap_err();
    let DecodeError::DecoderFailed(failure) = err else {
        panic!("{err:?}")
    };
    assert!(matches!(
        find_source::<codec_aac::decode::usac::DecodeError>(&failure),
        Some(codec_aac::decode::usac::DecodeError::MissingHistory { bit: 0 })
    ));
}

#[test]
fn unsupported_synthesis_does_not_block_tcx_or_sbr_syntax() {
    use crate::audio::expanded_unit;

    // A preceding TCX division supplies the arithmetic model. No PCM
    // decoder for linear prediction is required to locate these fields.
    let tcx = &[0xc6, 0x50, 0x00, 0x30, 0x0f, 0xd8][..];
    let next = &[0x46, 0x50, 0x00, 0x02, 0x01, 0xfb, 0x00][..];
    let s = file(&[(MONO, &[tcx, next])]);
    let view = expanded_unit(&s, FrameId(2));
    let tree = &view.tree;
    assert!(
        tree.find_by_path("tcx_coding[0].arith_reset_flag")
            .is_some()
    );
    assert!(tree.find_by_path("previous_window_missing").is_none());
    assert_eq!(
        tree.find_by_path("byte_alignment")
            .unwrap()
            .span
            .wire_bits(),
        7
    );

    // 2:1 SBR. The middle packet changes PVC and keeps the first
    // packet's header. The selected packet signals neither of them.
    let asc = &[0xf9, 0x46, 0x23, 0x61, 0x00, 0xab, 0x20];
    let header = &[0x80, 0x00, 0x04, 0xf5, 0x9a, 0xa6, 0x10, 0, 0, 0][..];
    let change = &[0, 0, 2, 0x11, 0x80, 0, 0, 0, 0][..];
    let reuse = &[0, 0, 1, 0, 0, 0, 0][..];
    let s = file(&[(asc, &[header, change, reuse])]);
    let view = expanded_unit(&s, FrameId(3));
    let tree = &view.tree;
    assert!(
        tree.find_by_path("sbr_invf[0].band[0].bs_invf_mode")
            .is_some()
    );
    assert!(tree.find_by_path("previous_sbr_info_missing").is_none());
    assert!(tree.find_by_path("previous_sbr_header_missing").is_none());
    assert!(tree.find_by_path("sbr_data").is_none());

    // The startup header is still in range for the penultimate request,
    // but not the last one. A cancelled pass publishes no partial page.
    let mut packets = vec![reuse; MAX_ANALYSIS_RECORDS + 2];
    packets[0] = header;
    packets[1] = change;
    let s = file(&[(asc, &packets)]);
    let limit = FrameId(MAX_ANALYSIS_RECORDS as u32 + 1);
    let unit_id = s.frame(limit).unwrap().sub_units[0];
    let unit = s.sub_unit(unit_id).unwrap();
    let inspector = crate::playback().unit_inspector(&s, unit_id).unwrap();
    let mut calls = 0;
    let Err(error) = inspector(&s, unit, None, &mut || {
        calls += 1;
        calls > MAX_ANALYSIS_RECORDS + 10
    }) else {
        panic!("syntax replay did not observe cancellation")
    };
    assert!(matches!(
        find_source::<AudioIssue>(&error),
        Some(AudioIssue::Cancelled)
    ));
    let at_limit = expanded_unit(&s, limit);
    assert!(at_limit.tree.find_by_path("sbr_invf[0]").is_some());
    let beyond = expanded_unit(&s, FrameId(limit.0 + 1));
    assert!(beyond.tree.find_by_path("sbr_invf[0]").is_none());
    assert!(
        beyond
            .tree
            .find_by_path("previous_sbr_header_missing")
            .is_some()
    );
}

#[test]
fn ingestion_retains_lpd_syntax_through_a_conflicting_random_access_pre_roll() {
    // The embedded FD child would reject the outer TCX's LPD predecessor.
    // The real predecessor makes this AU and the next dependent one valid.
    let transition = &[
        0xc1, 0x20, 0x20, 0, 0xd1, 0x48, 1, 4, 0x9e, 0x36, 0xd1, 0x94, 0, 0x0c, 3, 0xf6,
    ][..];
    let next = &[0x23, 0x28, 0, 1, 0, 0xfd, 0x80][..];
    let s = file(&[(PRE_ROLL, &[ROLL_LPD, transition, next])]);
    for i in 1..=3 {
        let frame = s.frame(FrameId(i)).unwrap();
        assert!(!frame.is_corrupted, "AU {i}: {:?}", s.diagnostics);
        assert!(!record_preview_compatible(&s, frame));
    }
    let view = crate::audio::expanded_unit(&s, FrameId(3));
    let tree = &view.tree;
    assert!(tree.find_by_path("previous_window_missing").is_none());
    assert!(
        tree.find_by_path("tcx_coding[0].arith_reset_flag")
            .is_some()
    );
    assert_eq!(
        tree.find_by_path("byte_alignment")
            .unwrap()
            .span
            .wire_bits(),
        6
    );

    let cold = file(&[(PRE_ROLL, &[transition, next])]);
    assert!(cold.frame(FrameId(1)).unwrap().is_corrupted);
    let view = crate::audio::expanded_unit(&cold, FrameId(2));
    assert!(view.tree.find_by_path("previous_window_missing").is_some());
}

#[test]
fn reverse_seek_restores_the_model_and_filterbank_on_both_core_clocks() {
    for (asc, n, first, next) in [
        (MONO, 1024, -0.016308485, 0.038582068),
        (MONO_768, 768, -0.014935264, 0.03849284),
    ] {
        let s = file(&[(asc, &[FIRST, NEXT])]);
        assert!(s.track_capabilities(TrackId(0)).unwrap().preview_compatible);
        let mut cursor = crate::playback().audio();
        let b = cursor.decode_audio(&s, FrameId(2)).unwrap();
        let a = cursor.decode_audio(&s, FrameId(1)).unwrap();
        assert_eq!(a.sample_rate, 48_000);
        assert_eq!(a.layout, ChannelLayout::mono());
        assert_eq!((a.samples.len(), b.samples.len()), (n, n));
        assert!((a.samples[318] - first).abs() < 1e-7);
        assert!((b.samples[318] - next).abs() < 1e-7);
        let verified = cursor
            .decode_request(&s, FrameId(2), AudioPurpose::Verify, &mut || false)
            .unwrap();
        assert_eq!(verified.samples, b.samples);
        assert!(verified.probe.is_none() && verified.gaps.is_empty());
    }
}

#[test]
fn identical_descriptions_and_different_sources_do_not_share_state() {
    let s = file(&[(MONO, &[FIRST]), (MONO, &[FIRST, NEXT])]);
    let mut decoder = UsacDecoder::default();
    let first = decoder.decode_audio(&s, FrameId(1)).unwrap();
    let reset = decoder.decode_audio(&s, FrameId(3)).unwrap();
    assert_eq!(first.samples, reset.samples);
    let other = file(&[(MONO, &[FIRST]), (MONO, &[NEXT, NEXT])]);
    let err = decoder.decode_audio(&other, FrameId(4)).unwrap_err();
    let DecodeError::DecoderFailed(failure) = err else {
        panic!("{err:?}")
    };
    assert_eq!(failure.frame_id(), FrameId(3));
    assert_eq!(failure.stage(), "usac.preroll");
    assert!(matches!(
        find_source::<codec_aac::decode::usac::DecodeError>(&failure),
        Some(codec_aac::decode::usac::DecodeError::MissingHistory { .. })
    ));
    assert!(decoder.active.is_none());
}

#[test]
fn cancellation_drops_sequential_and_seek_state() {
    let s = file(&[(MONO, &[FIRST, NEXT, FIRST, FIRST])]);
    let mut decoder = UsacDecoder::default();
    for (id, at) in [(2, 3), (4, 4)] {
        decoder.decode_audio(&s, FrameId(1)).unwrap();
        let mut calls = 0;
        let result = decoder.decode_request(&s, FrameId(id), AudioPurpose::Pcm, &mut || {
            calls += 1;
            calls == at
        });
        assert!(matches!(result, Err(DecodeError::Cancelled)));
        assert!(decoder.active.is_none());
    }
    let next = decoder.decode_audio(&s, FrameId(2)).unwrap();
    assert!((next.samples[318] - 0.038582068).abs() < 1e-7);
}

#[test]
fn syntax_only_fd_cannot_hide_an_unsupported_pre_roll() {
    // A reset of the arithmetic model is not an independent transform.
    let reset = &[0x06, 0x40, 0x0c, 0x12, 0x78, 0xdb, 0][..];
    // Only the carried TCX model resolves this FD spectrum (ends at bit 30).
    let carried = &[0x06, 0x40, 0x08, 0x02][..];
    // An empty independent outer FD spectrum permits any predecessor.
    // Cold playback still has to synthesize the embedded TCX child.
    let embedded = &[0xc0, 0xe0, 0x20, 0, 0x84, 0x65, 0, 6, 0x60, 0, 0][..];
    let cold = file(&[(PRE_ROLL, &[carried])]);
    assert!(
        crate::audio::expanded_unit(&cold, FrameId(1))
            .tree
            .find_by_path("previous_window_missing")
            .is_some()
    );
    for prefix in [
        &[reset][..],
        &[ROLL_MISSING, reset],
        &[ROLL_LPD, reset],
        &[ROLL_LPD, carried],
        &[ROLL_LPD, ROLL_FIRST],
        &[&[0xc0][..], ROLL_FIRST],
    ] {
        let mut chunks = prefix.to_vec();
        let target = FrameId(chunks.len() as u32 + 1);
        chunks.extend([embedded, IPF, ROLL_FIRST, embedded]);
        let s = file(&[(PRE_ROLL, &chunks)]);
        let prior = FrameId(target.0 - 1);
        let view = crate::audio::expanded_unit(&s, prior);
        assert!(
            view.tree
                .find_by_path("arith_data[0].arith_finish")
                .is_some(),
            "{prefix:?} {:?}",
            s.diagnostics
        );
        let mut decoder = UsacDecoder::default();
        assert!(decoder.decode_audio(&s, prior).is_err());
        let f = s.frame(target).unwrap();
        assert!(!f.is_corrupted, "{prefix:?} {:?}", s.diagnostics);
        assert!(decoder.decode_audio(&s, target).is_err());
        assert!(
            !record_preview_compatible(&s, f),
            "{prefix:?} {:?}",
            s.diagnostics
        );
        assert!(
            s.diagnostics
                .iter()
                .any(|d| d.frame_id == Some(target) && d.code == "MP4_UNSUPPORTED_USAC_SAMPLE")
        );
        assert!(!s.track_capabilities(TrackId(0)).unwrap().preview_compatible);
        assert_eq!(
            s.mp4_usac_pre_roll(FrameId(target.0 + 1)),
            Some(Mp4UsacPreRoll::Restart)
        );
        let last = FrameId(target.0 + 3);
        assert!(record_preview_compatible(&s, s.frame(last).unwrap()));
        assert_eq!(decoder.decode_audio(&s, last).unwrap().samples.len(), 1024);
    }
}

#[test]
fn an_unused_lpd_pre_roll_does_not_block_continuous_fd_playback() {
    let packet = &[
        0x40, 0xe0, 0x20, 0, 0x84, 0x65, 0, 6, 0x63, 0x20, 5, 0xf4, 0x5c,
    ][..];
    let s = file(&[(PRE_ROLL, &[ROLL_FIRST, packet])]);
    assert!(s.mp4_usac_pre_roll(FrameId(2)).is_none());
    assert!(s.track_capabilities(TrackId(0)).unwrap().preview_compatible);
    let mut cursor = UsacDecoder::default();
    cursor.decode_audio(&s, FrameId(1)).unwrap();
    let hot = cursor.decode_audio(&s, FrameId(2)).unwrap();
    let seek = UsacDecoder::default().decode_audio(&s, FrameId(2)).unwrap();
    assert_eq!(hot.samples, seek.samples);
    assert_eq!(hot.samples.len(), 1024);

    let cold = file(&[(PRE_ROLL, &[packet])]);
    assert!(
        !cold
            .track_capabilities(TrackId(0))
            .unwrap()
            .preview_compatible
    );
    let err = cursor.decode_audio(&cold, FrameId(1)).unwrap_err();
    let DecodeError::UnsupportedTrack(failure) = err else {
        panic!("{err:?}")
    };
    assert_eq!(
        find_source::<SynthesisLimit>(&failure),
        Some(&SynthesisLimit::Unsupported {
            bit: 37,
            tool: UnsupportedTool::LpdRate
        })
    );
}

#[test]
fn unsupported_tool_preserves_the_sample_and_the_preroll_cause() {
    let s = file(&[(MONO, &[FIRST, LPD, FIRST])]);
    let caps = s.track_capabilities(TrackId(0)).unwrap();
    assert!(
        !caps.preview_compatible && caps.syntax_inspectable,
        "{caps:?} {:?}",
        s.diagnostics
    );
    let mut decoder = UsacDecoder::default();
    decoder.decode_audio(&s, FrameId(1)).unwrap();
    for (id, stage) in [(2, "usac.decode"), (3, "usac.preroll")] {
        let f = s.frame(FrameId(id)).unwrap();
        assert!(!f.is_corrupted);
        assert_eq!(record_preview_compatible(&s, f), id == 3);
        let err = decoder.decode_audio(&s, f.id).unwrap_err();
        let DecodeError::UnsupportedTrack(failure) = err else {
            panic!("{err:?}")
        };
        assert_eq!((failure.frame_id(), failure.stage()), (FrameId(2), stage));
        assert_eq!(
            find_source::<SynthesisLimit>(&failure),
            Some(&SynthesisLimit::Unsupported {
                bit: 1,
                tool: UnsupportedTool::LpdRate
            })
        );
        assert!(decoder.active.is_none());
    }
}

#[test]
fn a_damaged_target_is_rejected_before_warming_any_predecessor() {
    use yams_diagnostics::Diagnostic;

    let damaged = &[0xc0][..];
    let mut beyond_budget = vec![EMPTY; MAX_ANALYSIS_RECORDS + 2];
    beyond_budget.push(damaged);
    for (config, run) in [
        (MONO, [LPD, damaged].as_slice()),
        (MONO, &[damaged, damaged]),
        (MONO, &[FIRST, damaged]),
        (PRE_ROLL, &beyond_budget),
    ] {
        let s = file(&[(config, run)]);
        let target = FrameId(run.len() as u32);
        assert!(s.frame(target).unwrap().is_corrupted);
        let mut cursor = UsacDecoder::default();
        let error = cursor
            .decode_request(&s, target, AudioPurpose::Verify, &mut || false)
            .unwrap_err();
        let DecodeError::DecoderFailed(failure) = error else {
            panic!("{error:?}");
        };
        assert_eq!(failure.frame_id(), target);
        assert_eq!(failure.stage(), "usac.decode");
        assert_eq!(failure.diagnostic().unwrap().code(), "audio.damaged");
        assert!(cursor.active.is_none());
    }
}

#[test]
fn an_earlier_entry_preserves_overlap_after_a_broken_or_unresolved_run() {
    for bad in [&[0xc0][..], ROLL_MISSING] {
        let s = file(&[(PRE_ROLL, &[bad, IPF, EMPTY, IPF])]);
        let mut cursor = UsacDecoder::default();
        for id in [2, 3] {
            cursor.decode_audio(&s, FrameId(id)).unwrap();
        }
        let continuous = cursor.decode_audio(&s, FrameId(4)).unwrap();
        let seek = UsacDecoder::default().decode_audio(&s, FrameId(4)).unwrap();
        assert_eq!(continuous.samples, vec![0.; 1024]);
        assert_eq!(seek.samples, continuous.samples);
    }
}

#[test]
fn complete_pre_roll_recovers_after_damage_but_never_replaces_continuous_overlap() {
    let s = file(&[(
        PRE_ROLL,
        &[ROLL_FIRST, EMPTY, IPF, &[0xc0], EMPTY, IPF, EMPTY],
    )]);
    let mut decoder = UsacDecoder::default();
    let tail = decoder.decode_audio(&s, FrameId(2)).unwrap().samples;
    assert!((tail[318] - 0.043246284).abs() < 1e-7);
    assert_eq!(
        s.mp4_usac_pre_roll(FrameId(3)),
        Some(Mp4UsacPreRoll::Fallback)
    );
    assert_eq!(
        decoder.decode_audio(&s, FrameId(3)).unwrap().samples,
        vec![0.; 1024]
    );
    assert_eq!(
        UsacDecoder::default()
            .decode_audio(&s, FrameId(3))
            .unwrap()
            .samples,
        vec![0.; 1024]
    );
    assert!(matches!(
        decoder.decode_audio(&s, FrameId(5)),
        Err(DecodeError::DecoderFailed(_))
    ));
    assert_eq!(decoder.decode_audio(&s, FrameId(6)).unwrap().samples, tail);
    assert_eq!(
        UsacDecoder::default()
            .decode_audio(&s, FrameId(7))
            .unwrap()
            .samples,
        vec![0.; 1024]
    );
}

#[test]
fn recovered_fd_windows_keep_the_coded_sequence_and_actual_overlap_owners() {
    let stop_kbd = &[0x94, 0x9c, 0x10, 0x49, 0xe3, 0x6c][..];
    let start_kbd = &[0x94, 0x8c, 0x10, 0x49, 0xe3, 0x6c][..];
    for (asc, end) in [(MONO, 576), (MONO_768, 432)] {
        let s = file(&[(asc, &[FIRST, stop_kbd, start_kbd, FIRST])]);
        for (id, coded) in [(2, "LongStop"), (4, "OnlyLong")] {
            let output = UsacDecoder::default()
                .decode_audio(&s, FrameId(id))
                .unwrap();
            let fields = &output.probe.as_ref().unwrap().regions[0].fields;
            let field = |name| fields.iter().find(|f| f.0 == name).map(|f| f.1.as_str());
            assert_eq!(field("Window sequence"), Some(coded));
            assert_eq!(field("Left window shape"), Some("KaiserBessel"));
            assert_eq!(field("Effective window"), (id == 4).then_some("LongStop"));
            let analysis = output.analysis();
            let window = |i| analysis.region_page(Some(0), Some(i), 0, 1).window.unwrap();
            let before = window(end - 1);
            let previous = before.previous.unwrap();
            assert_eq!(previous.sources[0].frame_id, FrameId(id - 1));
            assert_eq!(
                previous.value as f32 + before.current.value as f32,
                output.samples[end - 1]
            );
            assert!(window(end).previous.is_none());
        }
    }
}

#[test]
fn shortened_overlap_in_a_pre_roll_points_to_the_embedded_fd_child() {
    let mut w = roll_header(&[ROLL_FIRST]);
    w.write_bits(46, 0x0a4e_0824_f1b6).unwrap(); // LONG_STOP, KBD
    let s = file(&[(PRE_ROLL, &[&w.into_vec()])]);
    let id = FrameId(1);
    let output = UsacDecoder::default().decode_audio(&s, id).unwrap();
    let base = s.frame(id).unwrap().payload_range.start as u64 * 8;
    let analysis = output.analysis();
    let window = |i| analysis.region_page(Some(0), Some(i), 0, 1).window.unwrap();
    let before = window(575);
    let prior = before.previous.unwrap();
    assert_eq!(prior.sources[0].frame_id, id);
    assert_eq!(prior.sources[0].bits, base + 37..base + 83);
    assert_eq!(before.current.sources[0].bits, base + 83..base + 129);
    assert_eq!(
        prior.value as f32 + before.current.value as f32,
        output.samples[575]
    );
    assert!(window(576).previous.is_none());
}

#[test]
fn analysis_shows_stop_start_and_ends_short_overlap_before_zero_padding() {
    let start = &[0x94, 0x8c, 0x10, 0x49, 0xe3, 0x6c][..];
    let short = &[0x94, 0x94, 0x3f, 0x80][..];
    for (asc, end) in [(MONO, 576), (MONO_768, 432)] {
        let s = file(&[(asc, &[start, start, short, start])]);
        let mut cursor = UsacDecoder::default();
        for id in 1..=4 {
            let output = cursor.decode_audio(&s, FrameId(id)).unwrap();
            let region = &output.probe.as_ref().unwrap().regions[0];
            assert_eq!(
                region
                    .fields
                    .iter()
                    .any(|&(label, ref value)| label == "Effective window" && value == "StopStart"),
                matches!(id, 2 | 4),
            );
            if id == 1 {
                continue;
            }
            let analysis = output.analysis();
            let before = analysis
                .region_page(Some(0), Some(end - 1), 0, 1)
                .window
                .unwrap();
            let last = before.previous.unwrap();
            assert_eq!(last.sources[0].frame_id, FrameId(id - 1));
            assert_eq!(
                last.value as f32 + before.current.value as f32,
                output.samples[end - 1]
            );
            let after = analysis
                .region_page(Some(0), Some(end), 0, 1)
                .window
                .unwrap();
            assert!(after.previous.is_none());
            assert_eq!(after.current.value as f32, output.samples[end]);
        }
    }
}

#[test]
fn a_mixed_pair_exposes_transform_windows_only_on_the_fd_side() {
    let asc = &[0xf9, 0x4c, 0x46, 0x22, 0x04, 0];
    // Same two channels in either order. The entire CPE is one source.
    for (fd, au) in [
        (
            0,
            [
                0xaa, 0x46, 0x08, 0x24, 0xf1, 0xb6, 0x19, 0x16, 0x10, 0xc0, 0x3f, 0x6f, 0xec,
            ],
        ),
        (
            1,
            [
                0xc3, 0x22, 0xc2, 0x18, 0x07, 0xed, 0xfd, 0x94, 0x8c, 0x10, 0x49, 0xe3, 0x6c,
            ],
        ),
    ] {
        let stop = &[0x8e, 0x07, 0xda, 0x96, 0x00, 0x93, 0xc6, 0xda, 0xc2, 0xb0];
        let s = file(&[(asc, &[&au, stop])]);
        let output = UsacDecoder::default().decode_audio(&s, FrameId(1)).unwrap();
        let probe = output.probe.as_ref().unwrap();
        assert_eq!(probe.regions.len(), 2);
        assert!(probe.regions[fd].label.starts_with("USAC FD"));
        assert!(probe.regions[1 - fd].label.starts_with("USAC TCX"));
        assert_eq!(probe.regions[0].sources, probe.regions[1].sources);
        let analysis = output.analysis();
        let window = |ch| analysis.region_page(Some(ch), Some(384), 0, 1).window;
        assert!(window(1 - fd).is_none());
        assert_eq!(
            window(fd).unwrap().current.value as f32,
            output.samples[2 * 384 + fd]
        );

        let next = UsacDecoder::default().decode_audio(&s, FrameId(2)).unwrap();
        let next_probe = next.probe.as_ref().unwrap();
        let window = next
            .analysis()
            .region_page(Some(fd), Some(480), 0, 1)
            .window
            .unwrap();
        assert!(window.previous.is_some());
        assert!(
            next.analysis()
                .region_page(Some(1 - fd), Some(480), 0, 1)
                .window
                .is_none()
        );
        let sources = &next_probe.regions[1 - fd].sources;
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[1].bits, probe.regions[1 - fd].sources[0].bits);
    }
}

#[test]
fn a_pair_shares_coded_bits_but_keeps_each_channels_window_and_gain() {
    // Independent windows, the same four coefficients, gains 164 and
    // 160. The left channel signals LONG_START, the right ONLY_LONG.
    let asc = &[0xf9, 0x46, 0x43, 0x22, 0x04, 0x00];
    let pair = &[
        0x85, 0x23, 0x04, 0x12, 0x78, 0xdb, 0x50, 0x00, 0x41, 0x27, 0x8d, 0xb0,
    ][..];
    let s = file(&[(asc, &[pair, pair])]);
    let output = UsacDecoder::default().decode_audio(&s, FrameId(2)).unwrap();
    let analysis = output.analysis();
    let probe = output.probe.as_ref().unwrap();
    let [left, right] = probe.regions.as_slice() else {
        panic!("expected two outputs")
    };
    let base = (s.frame(FrameId(2)).unwrap().payload_range.start * 8) as u64;
    assert_eq!(left.sources, right.sources);
    let spectrum = |region: &analyzer_playback::AudioRegion| {
        region
            .series
            .iter()
            .find(|s| s.label == "Reconstructed spectrum")
            .unwrap()
            .values[0]
    };
    assert_ne!(spectrum(left), 0.);
    assert_eq!(spectrum(left), 2. * spectrum(right));
    assert_eq!(left.sources[0].bits, base + 1..base + 93);
    let before = |ch| {
        analysis
            .region_page(Some(ch), Some(575), 0, 1)
            .window
            .unwrap()
    };
    assert_eq!(
        before(0).previous.unwrap().sources,
        before(1).previous.unwrap().sources
    );
    for channel in 0..2 {
        let term = analysis
            .region_page(Some(channel), Some(576), 0, 1)
            .window
            .unwrap();
        assert_eq!(term.previous.is_some(), channel == 1);
        let old = term.previous.map_or(0., |v| v.value as f32);
        assert_eq!(
            term.current.value as f32 + old,
            output.samples[2 * 576 + channel]
        );
    }
}

#[test]
fn short_join_and_fade_control_are_both_scoped_to_their_contributing_samples() {
    let mut w = roll_header(&[ROLL_FIRST]);
    w.write_bits(46, 0x0a4e_0824_f1b6).unwrap(); // LONG_STOP, KBD
    let mut entry = w.into_vec();
    entry[1] |= 1; // applyCrossfade
    let s = file(&[(PRE_ROLL, &[&entry])]);
    let id = FrameId(1);
    let base = s.frame(id).unwrap().payload_range.start as u64 * 8;
    let output = UsacDecoder::default().decode_audio(&s, id).unwrap();
    let analysis = output.analysis();
    let probe = output.probe.as_ref().unwrap();
    for i in [0, 127, 128, 575, 576, 600] {
        let page = analysis.region_page(Some(0), Some(i), 0, 16);
        let has = |bits: std::ops::Range<u64>| {
            page.indices
                .iter()
                .any(|&r| probe.regions[r].sources.iter().any(|s| s.bits == bits))
        };
        assert_eq!(has(base + 15..base + 16), i < 128);
        assert_eq!(has(base + 37..base + 83), i < 128);
        assert!(has(base + 83..base + 129));
        assert_eq!(page.window.is_some(), i >= 128);
        assert_eq!(
            page.window.and_then(|w| w.previous).is_some(),
            (128..576).contains(&i)
        );
    }
}

#[test]
fn unsupported_pre_roll_never_advertises_a_fade_or_restart() {
    let fragmented = &[0xf9, 0x46, 0x23, 0x21, 0x1c, 0xc1, 0][..];
    for (asc, entry, expected) in [
        (
            PRE_ROLL,
            &[0xc0, 0xca, 0x30, 0x11, 0xcc, 0, 1, 0, 0, 0][..],
            UnsupportedTool::ConfigurationChange,
        ),
        (
            fragmented,
            &[0xc0, 0x35, 0xb0, 0xc8, 1, 4, 0x9e, 0x36, 0xc0],
            UnsupportedTool::FragmentedPreRoll,
        ),
    ] {
        let s = file(&[(asc, &[ROLL_FIRST, entry])]);
        let id = FrameId(2);
        assert!(!record_preview_compatible(&s, s.frame(id).unwrap()));
        assert_eq!(s.mp4_usac_pre_roll(id), None);
        assert!(
            s.diagnostics
                .iter()
                .any(|d| d.frame_id == Some(id) && d.code == "MP4_UNSUPPORTED_USAC_SAMPLE")
        );
        let mut cursor = UsacDecoder::default();
        cursor.decode_audio(&s, FrameId(1)).unwrap();
        let err = cursor.decode_audio(&s, id).unwrap_err();
        let DecodeError::UnsupportedTrack(failure) = err else {
            panic!("{err:?}")
        };
        assert!(
            matches!(find_source::<SynthesisLimit>(&failure),Some(SynthesisLimit::Unsupported{tool,..}) if *tool==expected)
        );
    }
}

#[test]
fn a_startup_fade_is_measured_after_pre_roll_but_not_during_continuous_playback() {
    // IPF, with applyCrossfade at bit 15. ROLL_FIRST primes an empty outer core.
    let entry = &[
        0xc1, 0x21, 0x20, 0, 0xd1, 0x48, 1, 4, 0x9e, 0x36, 0xc0, 0, 0,
    ][..];
    let s = file(&[(PRE_ROLL, &[&[0xc0], entry, entry])]);
    let id = FrameId(2);
    let base = s.frame(id).unwrap().payload_range.start as u64 * 8;
    assert_eq!(s.mp4_usac_pre_roll(id), Some(Mp4UsacPreRoll::Restart));
    assert!(record_preview_compatible(&s, s.frame(id).unwrap()));
    let mut cursor = UsacDecoder::default();
    let first = cursor.decode_audio(&s, id).unwrap();
    let plain = UsacDecoder::default()
        .decode_audio(&file(&[(PRE_ROLL, &[IPF])]), FrameId(1))
        .unwrap();
    let probe = first.probe.as_ref().unwrap();
    assert_eq!(probe.sources.last().unwrap().bits, base + 15..base + 16);
    let [core, fade] = probe.regions.as_slice() else {
        panic!("expected separate core and fade-in")
    };
    assert_eq!(core.sources.len(), 1);
    assert_eq!(fade.samples, 0..128);
    assert_eq!(fade.sources[0].bits, base + 15..base + 16);
    assert_eq!(fade.sources[1].bits, base + 37..base + 83);
    assert_eq!(fade.sources[2], core.sources[0]);
    let prefix = &fade.series[0];
    assert_eq!(prefix.label, "Output before fade-in");
    assert_eq!(&prefix.values[..], &plain.samples[..128]);
    assert_ne!(prefix.values[0], 0.);
    for i in 0..128 {
        assert_eq!(first.samples[i], plain.samples[i] * (i as f32 / 128.));
    }
    assert_eq!(first.samples[128..], plain.samples[128..]);
    let analysis = first.analysis();
    let window = |i| analysis.region_page(Some(0), Some(i), 0, 1).window;
    assert!(window(0).is_none() && window(127).is_none());
    let previous = window(128).unwrap().previous.unwrap();
    assert_eq!(previous.sources[0].frame_id, id);
    assert_eq!(previous.sources[0].bits, base + 37..base + 83);
    for purpose in [AudioPurpose::Pcm, AudioPurpose::Verify] {
        let played = UsacDecoder::default()
            .decode_request(&s, id, purpose, &mut || false)
            .unwrap();
        assert_eq!(played.samples, first.samples);
        assert!(played.probe.is_none());
    }
    // Replaying from the earlier restart retains the silent outer
    // transform. Neither the child nor the ramp may be applied again.
    let live = cursor.decode_audio(&s, FrameId(3)).unwrap();
    assert_eq!(live.samples, vec![0.; 1024]);
    assert_eq!(live.probe.as_ref().unwrap().sources.len(), 1);
    assert!(
        live.analysis()
            .region_page(Some(0), Some(0), 0, 1)
            .window
            .is_some()
    );
    assert_eq!(
        UsacDecoder::default()
            .decode_audio(&s, FrameId(3))
            .unwrap()
            .samples,
        live.samples
    );
    let warm = file(&[(PRE_ROLL, &[ROLL_FIRST, entry])]);
    assert_eq!(warm.mp4_usac_pre_roll(id), Some(Mp4UsacPreRoll::Fallback));
    assert_eq!(
        UsacDecoder::default()
            .decode_audio(&warm, id)
            .unwrap()
            .samples,
        plain.samples
    );
}

#[test]
fn a_repeated_config_fades_on_the_esbr_output_clock_and_keeps_the_qmf_history() {
    // 8:3 eSBR. Six octets of repeated config move the flag to bit 63.
    let asc = &[0xf9, 0x46, 0x23, 0x41, 0x1c, 0xc0, 0, 0xb2, 0][..];
    let packet = &[
        0x8a, 0x40, 0x08, 0x24, 0xf1, 0xb6, 0x82, 0, 1, 0x91, 0xd0, 0x05, 0xd9, 0x48, 1,
    ][..];
    let entry = &[
        0xc3, 0x0c, 0x34, 0x11, 0xcc, 0, 0x0b, 0x21, 0x20, 1, 0xf1, 0x48, 1, 4, 0x9e, 0x36, 0xd0,
        0x40, 0, 0x32, 0x3a, 0, 0xbb, 0x29, 0, 0x25, 0x20, 4, 0x12, 0x78, 0xdb, 0x41, 0, 0, 0xc8,
        0xe8, 2, 0xec, 0xa4, 0, 0x80,
    ][..];
    let s = file(&[(asc, &[entry, packet])]);
    let plain = file(&[(asc, &[packet, packet, packet])]);
    let mut cursor = UsacDecoder::default();
    let mut control = UsacDecoder::default();
    let first = cursor.decode_audio(&s, FrameId(1)).unwrap();
    let expected = control.decode_audio(&plain, FrameId(2)).unwrap();
    assert_eq!(first.samples.len(), 2048);
    let probe = first.probe.as_ref().unwrap();
    let base = s.frame(FrameId(1)).unwrap().payload_range.start as u64 * 8;
    let [.., pcm, fade] = probe.regions.as_slice() else {
        panic!()
    };
    assert_eq!(pcm.samples, 0..2048);
    assert_eq!(fade.samples, 0..128);
    assert_eq!(fade.sources[0].bits, base + 63..base + 64);
    assert_eq!(&fade.sources[1..], pcm.sources.as_slice());
    assert!(pcm.sources.iter().all(|s| s.bits.start > base + 63));
    let prefix = &fade.series[0];
    assert_eq!(prefix.label, "Output before fade-in");
    assert_eq!(&prefix.values[..], &expected.samples[..128]);
    assert!(probe.windows.is_empty());
    for i in 0..128 {
        assert_eq!(first.samples[i], expected.samples[i] * (i as f32 / 128.));
    }
    assert_eq!(first.samples[128..], expected.samples[128..]);
    let next = control.decode_audio(&plain, FrameId(3)).unwrap().samples;
    assert_eq!(cursor.decode_audio(&s, FrameId(2)).unwrap().samples, next);

    // Within budget the real prefix wins. Beyond it the target's
    // identical embedded configuration can seed random access.
    let warm = file(&[(asc, &[packet, entry])]);
    assert_eq!(
        warm.mp4_usac_pre_roll(FrameId(2)),
        Some(Mp4UsacPreRoll::Fallback)
    );
    let live = UsacDecoder::default()
        .decode_audio(&warm, FrameId(2))
        .unwrap();
    assert_eq!(live.samples, expected.samples);
    let mut packets = vec![packet; MAX_ANALYSIS_RECORDS + 2];
    let target = FrameId(packets.len() as u32 + 1);
    packets.extend([entry, packet]);
    let far = file(&[(asc, &packets)]);
    assert_eq!(
        far.mp4_usac_pre_roll(target),
        Some(Mp4UsacPreRoll::Fallback)
    );
    let seek = |id| {
        UsacDecoder::default()
            .decode_audio(&far, id)
            .unwrap()
            .samples
    };
    assert_eq!(seek(target), first.samples);
    assert_eq!(seek(FrameId(target.0 + 1)), next);
}

#[test]
fn analysis_distinguishes_embedded_overlap_from_an_actual_predecessor() {
    let s = file(&[(PRE_ROLL, &[IPF, IPF])]);
    let mut decoder = UsacDecoder::default();
    let first = decoder.decode_audio(&s, FrameId(1)).unwrap();
    let from_child = first.analysis().region_page(Some(0), Some(318), 0, 1);
    let child = from_child.window.unwrap();
    let source = &child.previous.as_ref().unwrap().sources[0];
    let start = |id| (s.frame(FrameId(id)).unwrap().payload_range.start * 8) as u64;
    assert_eq!(source.frame_id, FrameId(1));
    // The child starts at bit 35. Independence and extension presence
    // occupy the first two bits. Its core ends before the outer core.
    assert_eq!(source.bits, start(1) + 37..start(1) + 83);
    // The outer zero-band core consumes 20 bits. The final alignment
    // bit has no contribution to the transform.
    let inspected = crate::audio::expanded_unit(&s, FrameId(1));
    let alignment = inspected.tree.find_by_path("byte_alignment").unwrap();
    assert_eq!(alignment.span.start.to_wire_bits(), 103);
    assert_eq!(child.current.sources[0].bits, start(1) + 83..start(1) + 103);
    assert_eq!(child.previous.unwrap().value as f32, first.samples[318]);

    // Neither monitoring nor verification captures an analysis. Both
    // preserve the live first transform for the next selection.
    for purpose in [AudioPurpose::Pcm, AudioPurpose::Verify] {
        let mut cursor = UsacDecoder::default();
        let plain = cursor
            .decode_request(&s, FrameId(1), purpose, &mut || false)
            .unwrap();
        assert!(plain.probe.is_none());
        assert_eq!(plain.samples, first.samples);
        let second = cursor.decode_audio(&s, FrameId(2)).unwrap();
        let selected = second.analysis().region_page(Some(0), Some(318), 0, 1);
        let window = selected.window.unwrap();
        assert_eq!(window.current.sources[0].frame_id, FrameId(2));
        assert_eq!(
            window.current.sources[0].bits,
            start(2) + 83..start(2) + 103
        );
        let preceding = window.previous.unwrap();
        assert_eq!(preceding.value, 0.);
        assert_eq!(preceding.sources, child.current.sources);
        assert_eq!(second.samples[318], 0.);
    }
}

#[test]
fn missing_arithmetic_history_does_not_hide_a_later_complete_pre_roll() {
    let s = file(&[(PRE_ROLL, &[ROLL_MISSING, IPF, EMPTY])]);
    assert!(!s.frame(FrameId(1)).unwrap().is_corrupted);
    assert_eq!(
        s.mp4_usac_pre_roll(FrameId(2)),
        Some(Mp4UsacPreRoll::Restart)
    );
    let mut decoder = UsacDecoder::default();
    assert!(matches!(
        decoder.decode_audio(&s, FrameId(1)),
        Err(DecodeError::DecoderFailed(_))
    ));
    let output = decoder.decode_audio(&s, FrameId(2)).unwrap();
    assert!((output.samples[318] - 0.043246284).abs() < 1e-7);
    assert_eq!(
        UsacDecoder::default()
            .decode_audio(&s, FrameId(3))
            .unwrap()
            .samples,
        vec![0.; 1024]
    );
}

#[test]
fn replay_boundary_requires_more_than_an_independence_flag() {
    let mut packets = vec![EMPTY; MAX_ANALYSIS_RECORDS + 2];
    packets[0] = ROLL_FIRST;
    packets.push(IPF);
    let s = file(&[(PRE_ROLL, &packets)]);
    let at_limit = FrameId(MAX_ANALYSIS_RECORDS as u32 + 1);
    let mut cursor = UsacDecoder::default();
    assert_eq!(
        cursor.decode_audio(&s, at_limit).unwrap().samples,
        vec![0.; 1024]
    );
    let beyond = FrameId(at_limit.0 + 1);
    assert_eq!(
        cursor.decode_audio(&s, beyond).unwrap().samples,
        vec![0.; 1024]
    );
    let mut cold = UsacDecoder::default();
    assert!(matches!(
        cold.decode_audio(&s, beyond),
        Err(DecodeError::DecoderFailed(_))
    ));
    let output = cold.decode_audio(&s, FrameId(beyond.0 + 1)).unwrap();
    assert!((output.samples[318] - 0.043246284).abs() < 1e-7);
}

#[test]
fn seek_to_a_pre_roll_frame_uses_an_earlier_entry_for_the_real_overlap() {
    // The embedded warm-up is deliberately different from the actual
    // previous transform. Both entry points are inside the seek window.
    let mut packets = vec![EMPTY; MAX_ANALYSIS_RECORDS + 2];
    packets.extend([IPF, EMPTY, IPF]);
    let s = file(&[(PRE_ROLL, &packets)]);
    let target = FrameId(packets.len() as u32);
    let mut cursor = UsacDecoder::default();
    assert_eq!(cursor.decode_audio(&s, target).unwrap().samples[318], 0.);
    // Damage cuts the run before replay. The target itself can start cold.
    packets.pop();
    packets.extend([&[0xc0][..], IPF]);
    let s = file(&[(PRE_ROLL, &packets)]);
    let target = FrameId(packets.len() as u32);
    let output = cursor.decode_audio(&s, target).unwrap();
    assert!((output.samples[318] - 0.043246284).abs() < 1e-7);
}

#[test]
fn recovery_only_moves_forward_to_a_complete_entry() {
    // The LPD packet is valid but unsupported. Ingestion knows that the
    // next pre-roll re-establishes continuity even inside the seek budget.
    let mut packets = vec![EMPTY; MAX_ANALYSIS_RECORDS + 2];
    packets.extend([IPF, ROLL_LPD, IPF]);
    for run in [&packets[..], &[ROLL_MISSING, IPF, ROLL_LPD, IPF][..]] {
        let s = file(&[(PRE_ROLL, run)]);
        let target = FrameId(run.len() as u32);
        assert!(!s.frame(FrameId(target.0 - 1)).unwrap().is_corrupted);
        let access = Access::new(&s, s.frame(target).unwrap(), USAC_ID)
            .unwrap()
            .in_coded_order();
        let plan = ReplayPlan::try_new(&access, &mut || false).unwrap();
        assert_eq!(s.mp4_usac_pre_roll(target), Some(Mp4UsacPreRoll::Restart));
        assert_eq!(plan.first, 0);
        assert_eq!(plan.restart_after(0), None);
        let output = UsacDecoder::default().decode_audio(&s, target).unwrap();
        assert!((output.samples[318] - 0.043246284).abs() < 1e-7);
        let window = output
            .analysis()
            .region_page(Some(0), Some(318), 0, 1)
            .window
            .unwrap();
        let child = window.previous.unwrap();
        let start = (s.frame(target).unwrap().payload_range.start * 8) as u64;
        assert_eq!(child.sources[0].frame_id, target);
        assert_eq!(child.sources[0].bits, start + 37..start + 83);
    }
    packets.extend([EMPTY, IPF]);
    let s = file(&[(PRE_ROLL, &packets)]);
    let target = s.frame(FrameId(packets.len() as u32)).unwrap();
    let access = Access::new(&s, target, USAC_ID).unwrap().in_coded_order();
    let plan = ReplayPlan::try_new(&access, &mut || false).unwrap();
    assert_eq!(plan.first, 2);
    assert_eq!(plan.restart_after(1), Some(0));
    assert_eq!(
        UsacDecoder::default()
            .decode_audio(&s, target.id)
            .unwrap()
            .samples[318],
        0.
    );

    // Failures discovered only during synthesis can retry a later
    // verified fallback, never the packet that just failed.
    let s = file(&[(PRE_ROLL, &[ROLL_FIRST, IPF, EMPTY, IPF])]);
    let access = Access::new(&s, s.frame(FrameId(4)).unwrap(), USAC_ID)
        .unwrap()
        .in_coded_order();
    let plan = ReplayPlan::try_new(&access, &mut || false).unwrap();
    assert_eq!(plan.first, 3);
    assert_eq!(plan.restart_after(3), Some(2));
    assert_eq!(plan.restart_after(2), Some(0));
    assert_eq!(plan.restart_after(0), None);

    // An entry before the failed packet cannot fix a later failure.
    let s = file(&[(PRE_ROLL, &[ROLL_FIRST, IPF, ROLL_LPD, EMPTY])]);
    let err = UsacDecoder::default()
        .decode_audio(&s, FrameId(4))
        .unwrap_err();
    let DecodeError::UnsupportedTrack(failure) = err else {
        panic!("{err:?}")
    };
    assert_eq!(
        (failure.frame_id(), failure.stage()),
        (FrameId(3), "usac.preroll")
    );
}

#[test]
fn preserve_element_order_and_distinguish_every_signalled_position() {
    use Speaker::*;
    let surround = layout(&Layout::Predefined(LayoutIndex::Surround51)).unwrap();
    assert_eq!(
        surround.speakers(),
        &[
            FrontCenter,
            FrontLeft,
            FrontRight,
            SurroundLeft,
            SurroundRight,
            Lfe
        ]
    );
    assert_eq!(
        layout(&Layout::Predefined(LayoutIndex::DualMono))
            .unwrap()
            .speakers(),
        &[DualMonoLeft, DualMonoRight]
    );
    let distinct: std::collections::HashSet<_> = (0u8..32)
        .map(|code| speaker(Coded::try_from(code).unwrap()))
        .collect();
    assert_eq!(distinct.len(), 32);
}
