//! CRC-correct format 18 NAL units with independently encoded IDs.
//! A declaration of mapping 15, reads of 15 and 3, and full/dynamic
//! updates for display ID 2. DIFFERENT writes ID 15 and selects ID 7.
use crate::{
    AnalysisSession, ByteBacking, ByteSource, EntityAnchor, FieldDependency, FieldOrigin, Inputs,
    InspectView, SubUnit, formats, inspect::inspect_target_bytes, inspect_lineage_node, targets,
};
const MAPPING: &[u8] = &[
    0x7c, 0x01, 0x19, 0x08, 0x09, 0x08, 0x40, 0xe4, 0xd9, 0x42, 0x02, 0x1a, 0x00, 0x15, 0x5a, 0xaa,
    0x00, 0x7f, 0xf0, 0x03, 0xff, 0x00, 0x07, 0xfe, 0xd5, 0x14, 0x00, 0x68, 0x00, 0x50, 0x03, 0xe8,
    0x00, 0x18, 0x01, 0x50, 0x70, 0x06, 0x9c, 0x00, 0xe5, 0x00, 0x43, 0x00, 0x4c, 0x01, 0x48, 0x01,
    0x64, 0x00, 0x61, 0x80, 0x1b, 0xa0, 0x00, 0x40, 0x00, 0x00, 0x10, 0x01, 0x60, 0x06, 0x80, 0x1c,
    0x7f, 0x60, 0x06, 0x40, 0x07, 0x80, 0x20, 0xfe, 0x20, 0x01, 0xe0, 0x08, 0x80, 0x24, 0xcd, 0x3c,
    0xde, 0xa7, 0x80,
];
const REFERENCE: &[u8] = &[
    0x7c, 0x01, 0x19, 0x08, 0x09, 0x08, 0x40, 0xe4, 0xd9, 0x41, 0x42, 0x00, 0x33, 0xea, 0x7f, 0x91,
    0x80,
];
const OTHER: &[u8] = &[
    0x7c, 0x01, 0x19, 0x08, 0x09, 0x08, 0x40, 0xe4, 0xd9, 0x41, 0x48, 0xb6, 0xbe, 0xe8, 0x62, 0x80,
];
const STATIC: &[u8] = &[
    0x7c, 0x01, 0x19, 0x08, 0x09, 0x08, 0x40, 0xe4, 0xd9, 0x41, 0xc2, 0x0d, 0xa8, 0x00, 0x0f, 0xf8,
    0x50, 0x00, 0x17, 0xff, 0xf0, 0x00, 0x00, 0x03, 0x00, 0x2f, 0xff, 0xf0, 0x02, 0xa0, 0x06, 0xc8,
    0x00, 0x00, 0x03, 0x00, 0x0f, 0xff, 0xff, 0xff, 0xf0, 0x00, 0x00, 0x03, 0x00, 0x12, 0x56, 0x60,
    0x00, 0x03, 0x5e, 0xa2, 0x56, 0x6f, 0x9f, 0xce, 0xb1, 0xc2, 0x56, 0x64, 0x4c, 0xa0, 0x00, 0x0f,
    0xff, 0xf0, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x06, 0x4c, 0x00, 0xf8,
    0x0e, 0x15, 0x40, 0x00, 0x72, 0xd7, 0x43, 0x80,
];
const DYNAMIC: &[u8] = &[
    0x7c, 0x01, 0x19, 0x08, 0x09, 0x08, 0x40, 0xe4, 0xd9, 0x45, 0xc2, 0x0d, 0xa4, 0x30, 0x08, 0x03,
    0xdd, 0xc2, 0x58, 0x00, 0x06, 0xe7, 0x1a, 0xb7, 0x80,
];
const DIFFERENT: &[u8] = &[
    0x7c, 0x01, 0x19, 0x08, 0x09, 0x08, 0x40, 0xe4, 0xd9, 0x45, 0xcc, 0x10, 0x10, 0x90, 0x30, 0x08,
    0x03, 0xdd, 0xc2, 0x58, 0x00, 0x6f, 0x84, 0x4b, 0x9d, 0x80,
];
const NO_SEQUENCE: &[u8] = &[
    0x7c, 0x01, 0x19, 0x08, 0x09, 0x08, 0x33, 0x36, 0x90, 0x30, 0x08, 0x03, 0xdd, 0xc2, 0x58, 0x00,
    0x94, 0x7a, 0xfb, 0x26, 0x80,
];

fn source(units: &[&[u8]]) -> ByteSource {
    let mut input = Vec::new();
    for nal in units {
        input.extend_from_slice(&[0, 0, 0, 1]);
        input.extend_from_slice(nal);
    }
    ByteSource::from_bytes("dovi", input.into())
}

fn stream(units: &[&[u8]]) -> AnalysisSession {
    Inputs::from_source(source(units), formats::HEVC_ANNEX_B).unwrap()
}

#[test]
fn track_description_epoch_and_damage_bound_the_active_map() {
    use crate::{
        FrameId, SampleDescription, SessionBuilder, SessionOrigin, TrackId,
        ingest::{self, RecordMetadata},
    };
    // The same bytes are ingested with independently controlled container
    // facts. Every boundary occurs immediately before the second lookup.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Boundary {
        Track,
        Generation,
        Index,
        Epoch,
        Damage,
        Unsupported,
    }
    use Boundary::*;
    for boundary in [Track, Generation, Index, Epoch, Damage, Unsupported] {
        let bytes = source(&[MAPPING, REFERENCE, REFERENCE, REFERENCE]);
        let mut draft = ingest::ingest_source(&bytes, formats::HEVC_ANNEX_B).unwrap();
        match boundary {
            Track => {
                let mut extra = draft.tracks[0].clone();
                extra.id = TrackId(1);
                draft.tracks.push(extra);
                draft.frames[2].track_id = TrackId(1);
            }
            Damage => draft.frames[2].is_corrupted = true,
            Generation => {
                draft.container_configs.project =
                    Some(|_, id| Some(described(1, u64::from(id.0 >= 2), true)))
            }
            Index => {
                draft.container_configs.project =
                    Some(|_, id| Some(described(if id.0 < 2 { 1 } else { 2 }, 0, true)))
            }
            Epoch => {
                draft.container_configs.project =
                    Some(|_, id| Some(RecordMetadata::epoch(u64::from(id.0 >= 2))))
            }
            Unsupported => {
                draft.container_configs.project =
                    Some(|_, id| Some(described(1, 0, id != FrameId(2))))
            }
        }
        let session = SessionBuilder::new(formats::HEVC_ANNEX_B, SessionOrigin::Recording)
            .finish(bytes, draft)
            .unwrap();
        let prev = |i| field(&session, &view(&session, i), PREV);
        let declared = from(unit(&session, 0));
        assert_eq!(prev(1), declared, "{boundary:?}");
        assert_eq!(prev(2), MISSING, "{boundary:?}");
        assert_eq!(
            prev(3),
            if boundary == Track { declared } else { MISSING },
            "{boundary:?}"
        );
    }
    // A readable NAL inside an unsupported description must not install a
    // new mapping for the next supported sample, even with the same key.
    let bytes = source(&[MAPPING, REFERENCE]);
    let mut draft = ingest::ingest_source(&bytes, formats::HEVC_ANNEX_B).unwrap();
    draft.container_configs.project = Some(|_, id| Some(described(1, 0, id != FrameId(0))));
    let session = SessionBuilder::new(formats::HEVC_ANNEX_B, SessionOrigin::Recording)
        .finish(bytes, draft)
        .unwrap();
    assert_eq!(field(&session, &view(&session, 1), PREV), MISSING);
    fn described(index: u32, generation: u64, supported: bool) -> RecordMetadata {
        RecordMetadata {
            description: Some(SampleDescription {
                index,
                generation,
                has_configuration: true,
                in_band: false,
                supported,
            }),
            ..Default::default()
        }
    }
}

#[test]
fn appended_snapshots_can_explain_prior_fields_but_a_replaced_prefix_cannot() {
    use crate::{SessionBuilder, SessionOrigin, ingest};
    let first = source(&[MAPPING, REFERENCE]);
    let mut draft = ingest::ingest_source(&first, formats::HEVC_ANNEX_B).unwrap();
    let mut builder = SessionBuilder::new(formats::HEVC_ANNEX_B, SessionOrigin::LiveTransport);
    let a = builder.snapshot_appended(first, &mut draft).unwrap();
    let pinned = view(&a, 1);
    let later = source(&[MAPPING, REFERENCE, MAPPING, REFERENCE]);
    let mut draft = ingest::ingest_source(&later, formats::HEVC_ANNEX_B).unwrap();
    let b = builder
        .snapshot_appended(later.clone(), &mut draft)
        .unwrap();
    assert_eq!(field(&b, &pinned, PREV), from(unit(&a, 0)));
    assert_eq!(field(&b, &view(&b, 3), PREV), from(unit(&b, 2)));
    draft.frames[0].is_corrupted = true;
    let c = builder.snapshot(later, &mut draft).unwrap();
    assert!(pinned.field_dependencies(&c).is_empty());
    assert_eq!(field(&c, &view(&c, 1), PREV), MISSING);
    assert_eq!(field(&a, &pinned, PREV), from(unit(&a, 0)));
}
fn unit(session: &AnalysisSession, index: usize) -> &SubUnit {
    session
        .sub_units
        .iter()
        .filter(|u| u.inspect_target == targets::HEVC_NALU)
        .nth(index)
        .unwrap()
}

fn view(session: &AnalysisSession, index: usize) -> InspectView {
    let stack = session.resolve_lineage(EntityAnchor::SubUnit(unit(session, index).id));
    inspect_lineage_node(session, stack.active_node().unwrap()).unwrap()
}
fn field(session: &AnalysisSession, view: &InspectView, name: &str) -> Option<FieldDependency> {
    let node = view
        .tree
        .nodes
        .iter()
        .find(|n| n.name() == name)
        .unwrap_or_else(|| panic!("missing {name}, {:?}", view.error_message));
    view.field_dependencies(session).get(&node.id).copied()
}
fn from(source: &SubUnit) -> Option<FieldDependency> {
    Some(FieldDependency::Resolved {
        origin: FieldOrigin {
            frame: source.frame_id,
            unit: Some(source.id),
            before: source.byte_range.start,
        },
    })
}
const MISSING: Option<FieldDependency> = Some(FieldDependency::Missing);
const PREV: &str = "prev_vdr_rpu_id";
const AFFECTED: &str = "affected_dm_metadata_id";
const CURRENT: &str = "current_dm_metadata_id";

#[test]
fn declaration_order_replacement_and_display_signals_are_independent() {
    let session = stream(&[
        REFERENCE, MAPPING, OTHER, STATIC, DYNAMIC, DYNAMIC, MAPPING, REFERENCE,
    ]);
    let prev = |i| field(&session, &view(&session, i), PREV);
    // Inspect in reverse order. Seeking cannot rewrite earlier evidence.
    assert_eq!(prev(7), from(unit(&session, 6)));
    assert_eq!(prev(2), MISSING);
    assert_eq!(prev(0), MISSING);
    for i in [3, 4, 5] {
        let update = view(&session, i);
        assert_eq!(field(&session, &update, PREV), from(unit(&session, 1)));
        assert_eq!(
            field(&session, &update, AFFECTED),
            if i == 3 {
                None
            } else {
                from(unit(&session, 3))
            }
        );
        assert_eq!(field(&session, &update, CURRENT), None);
    }
    let ids = stream(&[MAPPING, DIFFERENT, NO_SEQUENCE]);
    let different = view(&ids, 1);
    assert_eq!(field(&ids, &different, AFFECTED), MISSING);
    assert_eq!(field(&ids, &different, CURRENT), MISSING);
    assert_eq!(
        field(&ids, &view(&ids, 2), "vdr_seq_info_present_flag"),
        MISSING
    );
}

#[test]
fn bad_replacements_and_end_markers_terminate_prior_evidence() {
    let mut broken = MAPPING.to_vec();
    broken[12] ^= 1;
    for boundary in [&broken[..], &[0x48, 1, 0x80], &[0x4a, 1, 0x80]] {
        let session = stream(&[MAPPING, REFERENCE, boundary, REFERENCE]);
        assert_eq!(
            field(&session, &view(&session, 1), PREV),
            from(unit(&session, 0))
        );
        assert_eq!(field(&session, &view(&session, 3), PREV), MISSING);
        if boundary == broken {
            assert!(view(&session, 2).field_dependencies(&session).is_empty());
        }
    }
    let mut other_layer = MAPPING.to_vec();
    other_layer[1] = 9;
    let session = stream(&[&other_layer, REFERENCE]);
    assert_eq!(field(&session, &view(&session, 1), PREV), MISSING);
}

#[test]
fn detached_bytes_cannot_use_a_record_as_evidence() {
    let session = stream(&[MAPPING, REFERENCE]);
    let record = unit(&session, 1).frame_id;
    let bytes = ByteBacking::Decoded {
        bytes: REFERENCE.into(),
    };
    let detached =
        inspect_target_bytes(&session, targets::HEVC_NALU, "copy", bytes, Some(record)).unwrap();
    assert_eq!(field(&session, &detached, PREV), MISSING);
    assert_eq!(
        field(&session, &view(&session, 1), PREV),
        from(unit(&session, 0))
    );
    let unrelated = stream(&[MAPPING, REFERENCE]);
    assert!(view(&session, 1).field_dependencies(&unrelated).is_empty());
}

#[test]
fn unsupported_profile_does_not_require_a_format_18_sequence() {
    // Format 18, profile 2, level 0, no sequence, six unsupported bits.
    let s = stream(&[&[
        0x7c, 0x01, 0x19, 0x08, 0x09, 0x10, 0x00, 0x21, 0xa2, 0x16, 0xdd, 0x80,
    ]]);
    let v = view(&s, 0);
    assert_eq!(
        crate::inspect::dolby_vision_metadata(&v).unwrap().partial,
        1
    );
    assert_eq!(field(&s, &v, "vdr_seq_info_present_flag"), None);
    let supported = stream(&[NO_SEQUENCE]);
    let flag = "vdr_seq_info_present_flag";
    for (session, expected) in [(&s, None), (&supported, MISSING)] {
        let mut cut = view(session, 0);
        let last = cut
            .tree
            .nodes
            .iter()
            .position(|n| n.name() == flag)
            .unwrap();
        cut.tree.nodes.truncate(last + 1);
        cut.tree.output_budget_exhausted = true;
        assert_eq!(
            crate::inspect::dolby_vision_metadata(&cut)
                .unwrap()
                .budget_limited,
            1
        );
        assert_eq!(field(session, &cut, flag), expected);
    }
}

#[test]
fn http_flv_expansion_uses_the_corresponding_tag_for_dovi() {
    use crate::tests::push_video_tag;
    let movie = Inputs::from_bytes(
        "source.mp4",
        include_bytes!("../../../../../decode/tests/nclx-hevc.mp4")
            .as_slice()
            .into(),
        None,
    )
    .unwrap();
    let hvcc = movie
        .source
        .slice(movie.frames[0].payload_range.clone())
        .unwrap();
    let mut flv = b"FLV\x01\x01\0\0\0\x09\0\0\0\0".to_vec();
    push_video_tag(&mut flv, 0, b"\x90hvc1", hvcc);
    for (time, data) in [(1, MAPPING), (2, REFERENCE)] {
        let nalu = [&(data.len() as u32).to_be_bytes()[..], data].concat();
        push_video_tag(&mut flv, time, b"\x93hvc1", &nalu);
    }
    let s = crate::demo::http_flv_demo_unsplit(flv.into()).unwrap();
    let expected = from(s.sub_unit(s.frames[1].sub_units[0]).unwrap());
    let packet = s.frames[2].packet_ids[0];
    let stack = s.resolve_lineage(EntityAnchor::Packet(packet));
    let tag = inspect_lineage_node(&s, stack.active_node().unwrap()).unwrap();
    assert_eq!(field(&s, &tag, PREV), expected);
    let event = s
        .transport
        .iter()
        .find(|e| {
            s.transport_packet_range(e.id)
                .contains(&s.packet(packet).unwrap().index)
        })
        .unwrap();
    let stack = s.resolve_lineage(EntityAnchor::Transport(event.id));
    let mut chunk = inspect_lineage_node(&s, stack.active_node().unwrap()).unwrap();
    let row = chunk
        .transport_packet_nodes()
        .find(|(_, id)| *id == packet)
        .unwrap()
        .0;
    assert!(chunk.expand_transport_packet(&s, row));
    assert_eq!(field(&s, &chunk, PREV), expected);
}

#[test]
fn tree_budget_does_not_hide_a_visible_reference() {
    let s = stream(&[REFERENCE, MAPPING, REFERENCE]);
    for (index, expected) in [(0, MISSING), (2, from(unit(&s, 1)))] {
        let mut v = view(&s, index);
        let crc = v
            .tree
            .nodes
            .iter()
            .position(|node| node.name() == "rpu_data_crc32")
            .unwrap();
        v.tree.nodes.truncate(crc);
        v.tree.output_budget_exhausted = true;
        let counts = crate::inspect::dolby_vision_metadata(&v).unwrap();
        assert_eq!(
            (counts.budget_limited, counts.partial, counts.readable),
            (1, 0, 0)
        );
        assert_eq!(field(&s, &v, PREV), expected);
    }
}
