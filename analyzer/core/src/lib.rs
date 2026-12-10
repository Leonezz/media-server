pub mod demo;
pub mod detect;
pub mod doctor;
pub mod errors;
pub mod export;
pub mod filter;
pub mod ingest;
pub mod inspect;
pub mod model;
pub mod source;

pub use detect::{InputFormat, detect_format};
pub use doctor::{DiagnosticIssue, DiagnosticSeverity, DoctorConfig, StreamDoctor};
pub use errors::{AnalyzerError, AnalyzerResult};
pub use export::{ExportRange, export_doctor_json, export_doctor_markdown, export_sample_bytes};
pub use filter::{FilterExpr, FilterMode, QuickFilter};
pub use inspect::{InspectView, format_syntax_tree_text, inspect_layer};
pub use model::{
    AnalysisSession, CodecKind, DiagnosticId, FrameId, FrameKind, InspectTarget, LineageBreadcrumb,
    LineageLayer, MediaFrame, MediaTrack, PacketId, PacketRecord, SessionSummary, SignalingEvent,
    SignalingId, SubUnit, SubUnitId, SubUnitKind, TrackId, TrackKind,
};
pub use source::ByteSource;

#[cfg(test)]
mod tests {
    use wire_codec::SyntaxValue;

    use super::*;

    #[test]
    fn test_demo_flv_ingestion_lineage_inspection_doctor_filter_and_export() {
        let raw = demo::build_demo_flv_bytes();
        let session = AnalysisSession::from_bytes("demo.flv", raw, None).unwrap();

        assert_eq!(session.format, InputFormat::Flv);
        assert!(session.tracks.len() >= 2);
        assert!(session.summary.keyframe_count >= 2);

        // Expect DTS rollback + corrupted frame from intentional anomalies
        assert!(session.diagnostics.iter().any(|d| d.code == "DTS_ROLLBACK"));
        assert!(
            session
                .diagnostics
                .iter()
                .any(|d| d.code == "CORRUPTED_FRAME")
        );

        // Verify reference-chain propagation marks P-frames after corrupted frame until GOP 2 IDR
        let propagated_count = session
            .frames
            .iter()
            .filter(|f| f.is_error_propagated)
            .count();
        assert_eq!(propagated_count, 2);

        // On-demand WireInspect on FLV Tag #1 (avcC sequence header) and its inner H264AvccConfig sub-unit
        let avcc_frame = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::Config && f.codec == CodecKind::H264)
            .expect("avcC frame present");
        let lineage = session.lineage_for_frame(avcc_frame.id);
        assert_eq!(lineage.layers.len(), 2);

        let tag_view = inspect_layer(&session, &lineage.layers[0]).unwrap();
        assert_eq!(
            tag_view
                .tree
                .find_by_path("tag_header.tag_flags.tag_type")
                .unwrap()
                .value,
            SyntaxValue::UInt(9)
        );

        let avcc_view = inspect_layer(&session, &lineage.layers[1]).unwrap();
        assert_eq!(
            avcc_view
                .tree
                .find_by_path("AVCProfileIndication")
                .unwrap()
                .value,
            SyntaxValue::UInt(100)
        );

        // Inspect child SPS sub-unit and verify RBSP 0x03 EBSP escape offsets
        let sps_sub = session
            .sub_units_of(avcc_frame.id)
            .into_iter()
            .find(|s| s.inspect_target == InspectTarget::H264Sps)
            .expect("SPS child sub-unit inside avcC");
        let sps_lineage = session.lineage_for_sub_unit(sps_sub.id);
        let sps_view = inspect_layer(&session, sps_lineage.layers.last().unwrap()).unwrap();
        assert!(
            !sps_view.tree.ebsp_escapes.is_empty(),
            "expected SPS RBSP inspection to capture 0x03 EBSP escape offsets"
        );

        // Filter expression evaluation
        let expr = FilterExpr::parse("frame.type == \"key\" || frame.corrupted == true")
            .unwrap()
            .unwrap();
        let matched: Vec<_> = session
            .frames
            .iter()
            .filter(|f| expr.matches(f, &session))
            .collect();
        assert!(matched.len() >= 3);

        // GOP-snapped sample export starting on a delta frame inside GOP 1
        let first_delta_idx = session
            .frames
            .iter()
            .position(|f| f.kind == FrameKind::VideoDelta)
            .unwrap();
        let exported = export_sample_bytes(
            &session,
            ExportRange {
                start_frame: first_delta_idx,
                end_frame: first_delta_idx + 1,
                snap_to_gop_idr: true,
            },
        )
        .unwrap();
        let reingested = AnalysisSession::from_bytes("slice.flv", exported, None).unwrap();
        assert!(
            reingested
                .frames
                .iter()
                .any(|f| f.kind == FrameKind::VideoKey),
            "exported GOP-snapped slice must include preceding IDR keyframe"
        );
    }

    #[test]
    fn test_annexb_h264_ingest_and_inspect() {
        let raw = tokio_util::bytes::Bytes::from_static(&[
            0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x1f, 0xac, 0xd9, 0x40, 0x50, 0x05, 0xbb,
            0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10, 0x00, 0x00, 0x03, 0x03, 0xc0, 0xf1, 0x83,
            0x19, 0x60, //
            0x00, 0x00, 0x00, 0x01, 0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0, //
            0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21,
        ]);
        let session = AnalysisSession::from_bytes(
            "sample.h264",
            raw,
            Some(std::path::Path::new("sample.h264")),
        )
        .unwrap();
        assert_eq!(session.format, InputFormat::AnnexBH264);
        assert_eq!(session.frames.len(), 3);
        assert_eq!(session.summary.keyframe_count, 1);

        let sps_lineage = session.lineage_for_sub_unit(session.sub_units[0].id);
        let sps_view = inspect_layer(&session, sps_lineage.layers.last().unwrap()).unwrap();
        assert!(sps_view.error_message.is_none());
        assert!(!sps_view.tree.ebsp_escapes.is_empty());
    }
}
