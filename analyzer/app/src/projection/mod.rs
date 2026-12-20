use std::ops::Range;

use analyzer_core::{EntityAnchor, LayerRole};
use rust_i18n::t;
use serde::{Deserialize, Serialize};

mod bytes;
pub use bytes::{ByteDomain, ByteProjection};
mod dependencies;
mod filters;
mod guide;
mod interleave;
mod layers;
pub use guide::ContextGuide;
pub use interleave::{InterleaveWindow, InterleavedRecord, TimingField, TransportPart};
pub use layers::{SyntaxLayer, SyntaxLayers, SyntaxScope, TimingMode};
mod overview;
pub use overview::{
    EvidenceAction, OverviewClock, OverviewImages, OverviewIssueGroup, OverviewList,
    OverviewProjection, OverviewSource, OverviewTrack, format_track_capability_reason,
};
mod prediction;
mod presentation;
pub use presentation::{
    PresentationIndex, PresentationLanes, PresentationPoint, PresentationTrack, frame_badge,
};
mod record_map;
pub use record_map::{RecordLane, RecordMap, RecordPart, RecordPartKind};
mod reconstruction;
mod reference_usage;
mod stage;
mod timeline;
mod timing;
pub use dependencies::{DependencyGroup, DependencyReport, DependencyRow, project_dependencies};
pub use filters::{FilterMatrix, FilterReport, FilterStep, project_filters};
pub use prediction::{
    DecisionGroup, DecisionLink, DecisionRow, PredictionReport, project_prediction,
};
pub use reconstruction::{
    BlockMatrix, MatrixField, MatrixStage, ReconstructionReport, ReconstructionSelection,
    project_reconstruction,
};
pub use reference_usage::{
    ReferenceCoverage, ReferencePoint, ReferenceRegion, ReferenceSlot, ReferenceUsage,
    project_reference_point,
};
pub use stage::*;
pub use timeline::*;
pub use timing::{
    TimingPoint, TimingWindow, event_time, format_micros, previous_media, timing_window,
};

/// Logical navigation target emitted by contextual semantic actions on syntax or metadata nodes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ViewTarget {
    SelectAnchor(EntityAnchor),
    SelectLayer(LayerRole),
    ApplyFilter(String),
    InspectByteRange(Range<usize>),
}

/// Actionable affordance derived from inspecting a [`wire_codec::SyntaxNode`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticAction {
    pub label: String,
    pub target: ViewTarget,
}

/// Derive contextual cross-view navigation actions for an inspected [`wire_codec::SyntaxNode`].
pub fn actions_for_syntax_node(node: &wire_codec::SyntaxNode) -> Vec<SemanticAction> {
    let mut actions = Vec::new();
    let name_lc = node.name().to_ascii_lowercase();

    match &node.value {
        wire_codec::SyntaxValue::UInt(v) => {
            if name_lc.contains("sps") && name_lc.contains("id") {
                actions.push(SemanticAction {
                    label: t!("syntax_filter_id", kind = "SPS", id = v).into_owned(),
                    target: ViewTarget::ApplyFilter(format!("syntax.{} == {v}", node.name())),
                });
            } else if name_lc.contains("pps") && name_lc.contains("id") {
                actions.push(SemanticAction {
                    label: t!("syntax_filter_id", kind = "PPS", id = v).into_owned(),
                    target: ViewTarget::ApplyFilter(format!("syntax.{} == {v}", node.name())),
                });
            } else {
                actions.push(SemanticAction {
                    label: t!("syntax_filter_value", field = node.name(), value = v).into_owned(),
                    target: ViewTarget::ApplyFilter(format!("syntax.{} == {v}", node.name())),
                });
            }
        }
        wire_codec::SyntaxValue::Bool(v) => {
            actions.push(SemanticAction {
                label: t!("syntax_filter_value", field = node.name(), value = v).into_owned(),
                target: ViewTarget::ApplyFilter(format!("syntax.{} == {v}", node.name())),
            });
        }
        wire_codec::SyntaxValue::BytesRange { start, len } if *len > 0 => {
            let s = *start as usize;
            let e = s + *len as usize;
            actions.push(SemanticAction {
                label: t!("syntax_highlight_bytes", start = s, end = e).into_owned(),
                target: ViewTarget::InspectByteRange(s..e),
            });
        }
        _ => {}
    }

    actions
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_core::{AnalysisSession, CodecKind, FrameKind, demo};

    #[test]
    fn test_lineage_role_memory_and_siblings() {
        let session =
            AnalysisSession::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();

        let avcc = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::Config && f.codec == CodecKind::H264)
            .unwrap();
        let mut stack = session.resolve_lineage(EntityAnchor::Frame(avcc.id));
        assert_eq!(stack.slots.len(), 2);
        assert_eq!(stack.slots[0].role, LayerRole::Frame);
        assert_eq!(stack.slots[1].role, LayerRole::CodecConfig);

        // Selecting preferred role remembers user depth choice
        stack.select_preferred_role(LayerRole::Frame);
        assert_eq!(stack.active_slot, 0);
        assert_eq!(stack.active_node().unwrap().role, LayerRole::Frame);

        let key = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap();
        let mut key_stack = session.resolve_lineage(EntityAnchor::Frame(key.id));
        key_stack.select_preferred_role(LayerRole::CodecUnit);
        assert_eq!(key_stack.active_node().unwrap().role, LayerRole::CodecUnit);
    }

    #[test]
    fn picture_summary_tracks_sibling_nals_and_does_not_label_sei_as_a_slice() {
        use analyzer_core::{FrameId, PacketId};
        // Two IDR slices preceded by SEI, then a trailing orphan AUD.
        let bytes = vec![
            0, 0, 1, 0x67, 0x42, 0xc0, 0x0a, 0xda, 0x25, 0xb0, 0x11, 0, 0, 3, 0, 1, 0, 0, 3, 0,
            0x3c, 0x0f, 0x12, 0x26, 0xa0, 0, 0, 1, 0x68, 0xce, 0x0f, 0xc8, 0, 0, 1, 6, 6, 1, 0xc4,
            0x80, 0, 0, 1, 0x65, 0x88, 0x84, 0x3a, 0x26, 0x28, 0, 0, 1, 0x65, 0x62, 0x21, 0x0e,
            0x89, 0x8a, 0, 0, 1, 9, 0x10,
        ];
        let session = AnalysisSession::from_bytes(
            "slices.h264",
            bytes.into(),
            Some(std::path::Path::new("slices.h264")),
        )
        .unwrap();
        let mut stack = session.resolve_lineage(EntityAnchor::Packet(PacketId(2)));
        let read = |stack: &_| project_video_references(&session, FrameId(2), stack).unwrap();
        assert_eq!(read(&stack), "POC 0 · frame_num 0 · reference");
        stack.step_sibling(0, 1);
        assert!(read(&stack).ends_with("Slice 1/2 · I"));
        stack.step_sibling(1, 1);
        assert!(read(&stack).ends_with("Slice 2/2 · I"));
        assert!(matches!(
            project_stage_data(&session, EntityAnchor::Frame(FrameId(3))),
            StageDataKind::Metadata {
                kind: MetadataKind::Codec,
                ..
            }
        ));
    }

    #[test]
    fn graph_links_open_the_listing_slice_and_keep_both_candidate_lists() {
        use analyzer_core::{FrameId, SubUnitId};
        // libx264, POC 0, 6, 2. The B picture has an AUD before its slice.
        let bytes = vec![
            0, 0, 1, 0x67, 0x64, 0, 0x0a, 0xac, 0xd3, 8, 0x36, 0xc0, 0x44, 0, 0, 3, 0, 4, 0, 0, 3,
            0, 0xc8, 0x3c, 0x48, 0x94, 0xe0, 0, 0, 1, 0x68, 0xea, 0xa3, 0xcb, 0x22, 0xc0, 0, 0, 1,
            0x65, 0x88, 0x84, 0, 0xcf, 0xcc, 0, 0, 1, 0x41, 0x9a, 0x26, 0xc8, 0x4b, 0xff, 0, 0, 1,
            9, 0x10, 0, 0, 1, 1, 0x9e, 0x42, 0xf2, 0x16, 0xff,
        ];
        let session = AnalysisSession::from_bytes(
            "links.h264",
            bytes.into(),
            Some(std::path::Path::new("links.h264")),
        )
        .unwrap();
        let graph = |id, anchor| {
            project_reference_graph(&session, FrameId(id), &session.resolve_lineage(anchor))
                .unwrap()
        };
        let p = graph(3, EntityAnchor::Frame(FrameId(3)));
        assert_eq!(p.dependent_target(0), Some((FrameId(4), SubUnitId(5))));
        assert_eq!(p.dependent_target(1), None);
        let b = graph(4, EntityAnchor::SubUnit(SubUnitId(5)));
        assert_eq!(
            b.slice().unwrap().lists,
            [vec![Some(FrameId(2))], vec![Some(FrameId(3))]]
        );
        assert!(b.dependents.is_empty());
        let aud = graph(4, EntityAnchor::SubUnit(SubUnitId(4)));
        assert!(aud.slice().is_none());
    }

    #[test]
    fn test_timeline_model_and_stage_projection() {
        let session =
            AnalysisSession::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();

        let tl = build_timeline_model(&session);
        assert!(
            tl.presentation
                .tracks()
                .any(|t| t.kind == analyzer_core::TrackKind::Video)
        );
        assert!(
            tl.presentation
                .tracks()
                .any(|t| t.kind == analyzer_core::TrackKind::Audio)
        );
        assert!(tl.frame_items.iter().any(|i| i.is_corrupted));
        assert_eq!(tl.frame_items.len(), session.frames.len());
        assert_eq!(tl.packet_items.len(), session.packets.len());
        let mut previous = std::collections::HashMap::new();
        for (frame, item) in session.frames.iter().zip(&tl.frame_items) {
            if matches!(
                frame.kind,
                FrameKind::VideoKey | FrameKind::VideoDelta | FrameKind::Audio
            ) {
                let expected = previous
                    .insert(frame.track_id, frame.pts_ms)
                    .map(|prev| frame.pts_ms - prev);
                assert_eq!(item.delta_pts_us, expected.map(|ms| ms * 1000));
            }
            for pid in &frame.packet_ids {
                assert_eq!(
                    tl.packet_items[pid.0 as usize].delta_pts_us,
                    item.delta_pts_us
                );
            }
        }
        assert!(
            tl.frame_items
                .iter()
                .any(|i| i.category == TimelineItemCategory::Config)
        );
        assert!(
            tl.frame_items
                .iter()
                .any(|i| i.category == TimelineItemCategory::Audio)
        );
        assert!(tl.packet_items.iter().all(|i| i.bitrate_kbps().is_none()));

        // Container Header -> Config card
        let hdr_stage = project_stage_data(&session, EntityAnchor::ContainerHeader);
        assert!(matches!(hdr_stage, StageDataKind::Config { .. }));

        // Video Keyframe -> Video stage
        let vkey = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap();
        assert!(matches!(
            project_stage_data(&session, EntityAnchor::Frame(vkey.id)),
            StageDataKind::Video { .. }
        ));

        // Audio frame metadata is available before PCM decoding completes.
        let aud = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::Audio)
            .unwrap();
        match project_stage_data(&session, EntityAnchor::Frame(aud.id)) {
            StageDataKind::Audio {
                frame_id, params, ..
            } => {
                assert_eq!(frame_id, aud.id);
                assert_eq!(params.sample_rate, Some(48_000));
                assert_eq!(params.channels, Some(2));
            }
            other => panic!("expected Audio stage, got {other:?}"),
        }

        // Script belongs to container metadata, independent of control messages.
        let script = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::Script)
            .unwrap();
        assert!(matches!(
            project_stage_data(&session, EntityAnchor::Frame(script.id)),
            StageDataKind::Metadata {
                kind: MetadataKind::Container,
                ..
            }
        ));
    }

    #[test]
    fn test_actions_for_syntax_node() {
        let session =
            AnalysisSession::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
        let avcc = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::Config && f.codec == CodecKind::H264)
            .unwrap();
        let stack = session.resolve_lineage(EntityAnchor::Frame(avcc.id));
        let codec_node = stack.active_node().expect("active node");
        let view =
            analyzer_core::inspect::inspect_lineage_node(&session, codec_node).expect("inspect");
        let prof_node = view
            .tree
            .find_by_path("AVCProfileIndication")
            .expect("avcC profile syntax node");
        let actions = actions_for_syntax_node(prof_node);
        assert!(
            actions
                .iter()
                .any(|a| matches!(a.target, ViewTarget::ApplyFilter(ref q) if q.contains("syntax.AVCProfileIndication")))
        );
    }
}
