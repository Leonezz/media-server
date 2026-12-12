pub mod builder;
mod index;
pub use builder::{SessionBuilder, SessionOrigin, SourceId};
pub use index::{FrameTime, SourceSpan};
pub mod demo;
pub mod detect;
pub mod doctor;
pub mod errors;
pub mod export;
pub mod filter;
pub mod ingest;
pub mod inspect;
pub mod lineage;
pub mod model;
pub mod schema;
mod snapshot;
pub mod source;
pub use snapshot::SnapshotVec;

pub use detect::{InputFormat, detect_format};
pub use doctor::{DiagnosticIssue, DiagnosticSeverity, DoctorConfig, StreamDoctor};
pub use errors::{AnalyzerError, AnalyzerResult};
pub use export::{
    ExportCapability, ExportRange, export_doctor_json, export_doctor_markdown, export_sample_bytes,
};
pub use filter::{FilterExpr, FilterMode, QuickFilter};
pub use inspect::{InspectView, format_syntax_tree_text, inspect_layer, inspect_lineage_node};
pub use lineage::{
    ByteBacking, EntityAnchor, LayerRole, LineageNode, LineageSlot, LineageStack, PayloadKind,
};
pub use model::{
    AnalysisSession, ClockDomain, CodecKind, DiagnosticId, FrameId, FrameKind, HttpPartKind,
    HttpRecord, InspectTarget, LineageBreadcrumb, LineageLayer, MediaFrame, MediaTrack, PacketId,
    PacketRecord, ProtocolStateEvent, SessionSummary, SignalingEvent, SignalingId, SubUnit,
    SubUnitId, SubUnitKind, TrackId, TrackKind, TransportEvent, TransportId,
};
pub use schema::{
    FieldCategory, FieldDescriptor, FieldRegistry, FieldSuggestion, FieldValue, FieldValueType,
};
pub use source::ByteSource;

#[cfg(test)]
mod tests {
    use wire_codec::{BitHit, BitPos, SyntaxValue};

    use super::*;

    #[test]
    fn raw_http_is_local_to_the_capture_and_skipped_by_serialization() {
        let event = TransportEvent {
            id: TransportId(0),
            index: 0,
            timestamp_us: 0,
            direction: "Tx".into(),
            protocol: "HTTP".into(),
            summary: "HTTP GET request".into(),
            byte_range: 0..0,
            inspect_target: InspectTarget::Http(HttpPartKind::Request),
            http: Some(HttpRecord {
                kind: HttpPartKind::Request,
                bytes: tokio_util::bytes::Bytes::from_static(
                    b"GET /?token=secret HTTP/1.1\r\n\r\n",
                ),
                data_range: 0..0,
                media_range: None,
            }),
        };
        let serialized = serde_json::to_value(&event).unwrap();
        assert!(serialized.get("http").is_none());
        assert!(!format!("{event:?}").contains("secret"));
        let decoded: TransportEvent = serde_json::from_value(serialized).unwrap();
        assert_eq!(decoded.inspect_target, event.inspect_target);
        assert!(decoded.http.is_none());
        assert!(decoded.no_bytes_reason().is_some());
    }

    #[test]
    fn transport_chunk_links_newly_completed_tags_without_rewriting_older_snapshots() {
        let bytes = demo::build_demo_flv_bytes();
        let whole = AnalysisSession::from_bytes("demo.flv", bytes.clone(), None).unwrap();
        let first = whole.packets[0].byte_range.clone();
        let second = whole.packets[1].byte_range.clone();
        let boundary = second.start + 3;

        // The first HTTP chunk includes an extended FLV header, one complete
        // tag and the first three bytes of a tag still being reconstructed.
        let mut payload = bytes[..9].to_vec();
        payload[5..9].copy_from_slice(&11u32.to_be_bytes());
        payload.extend_from_slice(b"ex");
        payload.extend_from_slice(&bytes[9..boundary]);
        let mut wire = format!("{:x}\r\n", payload.len()).into_bytes();
        let data_range = wire.len()..wire.len() + payload.len();
        wire.extend_from_slice(&payload);
        wire.extend_from_slice(b"\r\n");
        let http = HttpRecord {
            kind: HttpPartKind::Chunk,
            bytes: wire.into(),
            data_range: data_range.clone(),
            media_range: Some(first.start..boundary),
        };
        let id = TransportId(0);
        let mut draft = ingest::IngestDraft {
            container_header_range: Some(0..9),
            ..Default::default()
        };
        draft.transport.push(TransportEvent {
            id,
            index: 0,
            timestamp_us: 0,
            direction: "Rx".into(),
            protocol: "HTTP".into(),
            summary: "Chunk #1".into(),
            byte_range: 0..0,
            inspect_target: InspectTarget::Http(HttpPartKind::Chunk),
            http: Some(http.clone()),
        });
        let mut builder = SessionBuilder::new(InputFormat::Flv, SessionOrigin::ReconstructedFlv);
        let mut tags = ingest::flv::FlvTagIndexer::default();
        let mut append = |range: std::ops::Range<usize>| {
            tags.push_tag(&mut draft, &bytes.slice(range.clone()), range.start)
                .unwrap();
            builder.snapshot_appended(
                ByteSource::from_bytes("live", bytes.slice(..range.end + 4)),
                &mut draft,
            )
        };
        let old = append(first.clone());
        let new = append(second);
        assert_eq!(new.append_base_revision(), Some(old.revision));
        assert_eq!(old.transport_packet_range(id), 0..1);
        assert_eq!(new.transport_packet_range(id), 0..2);
        assert_eq!(new.transport_packets(id).count(), 2);
        assert_eq!(new.transport_packet_range(TransportId(1)), 0..0);
        assert_eq!(
            new.anchor_at_offset(first.start),
            Some(EntityAnchor::Packet(PacketId(0)))
        );
        let local_start = data_range.start + 15;
        assert_eq!(http.media_offset(local_start - 1), None);
        assert_eq!(http.media_offset(local_start), Some(first.start));
        assert_eq!(http.media_offset(data_range.end), None);
        assert!(new.transport_packet_at(id, local_start - 1).is_none());
        assert_eq!(
            new.transport_packet_at(id, local_start).unwrap().id,
            PacketId(0)
        );
        assert!(
            new.transport_packet_at(id, local_start + first.len())
                .is_none()
        );
        assert!(old.transport_packet_at(id, data_range.end - 1).is_none());
        assert_eq!(
            new.transport_packet_at(id, data_range.end - 1).unwrap().id,
            PacketId(1)
        );
        assert!(new.transport_packet_at(id, data_range.end).is_none());
        assert_eq!(
            http.packet_overlap(&new.packets[0]),
            Some(local_start..local_start + first.len())
        );
        assert_eq!(
            http.packet_overlap(&new.packets[1]),
            Some(data_range.end - 3..data_range.end)
        );
        assert_eq!(http.packet_overlap(&whole.packets[2]), None);

        let lineage = old.resolve_lineage(EntityAnchor::Transport(id));
        let node = lineage.active_node().unwrap();
        assert_eq!(node.role, LayerRole::Transport);
        let mut view = inspect_lineage_node(&old, node).unwrap();
        assert_eq!(view.raw_bytes, http.bytes);
        let data = view.tree.find_by_path("chunk_data").unwrap();
        assert_eq!(data.span.byte_range(), data_range);
        assert!(matches!(data.value, SyntaxValue::BytesRange { .. }));
        let payload = data.id;
        assert_eq!(view.transport_payload(), Some(payload));
        assert_eq!(view.transport_packet(payload), None);
        let packet = view.tree.find_by_path("chunk_data.packet[0]").unwrap().id;
        assert_eq!(view.transport_packet(packet), Some((PacketId(0), true)));
        assert!(view.tree.find_by_path("packet[1]").is_none());
        assert!(view.tree.find_by_path("flv_tag").is_none());
        assert_eq!(
            view.tree.node_at_bit(BitPos::from_byte(local_start)),
            BitHit::Node(packet)
        );
        assert!(view.expand_transport_packet(packet));
        let event = view
            .tree
            .find_by_path("script_data.value[0].string")
            .unwrap();
        assert_eq!(event.value, SyntaxValue::Text("onMetaData".into()));
        assert_eq!(&view.raw_bytes[event.span.byte_range()], b"onMetaData");
        let event_id = event.id;
        let event_start = event.span.start;
        assert_eq!(view.transport_packet(event_id), None);
        assert!(view.append_transport_packets(&new, old.packets.len()));
        assert_eq!(view.tree.node_at_bit(event_start), BitHit::Node(event_id));
        assert_eq!(view.transport_packet(packet), Some((PacketId(0), true)));
        let partial = view.tree.find_by_path("chunk_data.packet[1]").unwrap();
        assert_eq!(
            partial.span.byte_range(),
            data_range.end - 3..data_range.end
        );
        assert_eq!(partial.meaning.as_deref(), Some("FLV-Video · partial"));
        let fragment = partial.id;
        assert_eq!(view.transport_packet(fragment), Some((PacketId(1), false)));
        let delimiter = view.tree.find_by_path("chunk_delimiter").unwrap().id;
        for (byte, expected) in [
            (local_start - 1, payload),
            (local_start + first.len(), payload),
            (data_range.end - 1, fragment),
            (data_range.end, delimiter),
        ] {
            assert_eq!(
                view.tree.node_at_bit(BitPos::from_byte(byte)),
                BitHit::Node(expected)
            );
        }
        let order = view.tree.preorder_ids();
        assert!(order.ends_with(&[fragment, delimiter]));
        assert!(!view.append_transport_packets(&new, 0));
        assert!(!view.expand_transport_packet(packet));
        assert!(!view.expand_transport_packet(fragment));
        assert!(!view.expand_transport_packet(delimiter));
        assert_eq!(view.tree.preorder_ids(), order);
        assert_eq!(
            new.with_origin(SessionOrigin::Recording)
                .transport_packet_range(id),
            0..0
        );
    }

    #[test]
    fn test_demo_flv_ingestion_lineage_inspection_doctor_filter_and_export() {
        let raw = demo::build_demo_flv_bytes();
        let session = AnalysisSession::from_bytes("demo.flv", raw, None).unwrap();

        assert_eq!(session.format, InputFormat::Flv);
        assert!(session.tracks.len() >= 2);
        assert!(session.summary.keyframe_count >= 2);
        assert!(session.signaling.is_empty());
        assert_eq!(session.frames[0].kind, FrameKind::Script);
        for anchor in [
            EntityAnchor::Frame(FrameId(0)),
            EntityAnchor::Packet(PacketId(0)),
        ] {
            let stack = session.resolve_lineage(anchor);
            let view = inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
            assert_eq!(
                view.tree
                    .find_by_path("script_data.value[0].string")
                    .unwrap()
                    .value,
                SyntaxValue::Text("onMetaData".into())
            );
        }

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

    #[test]
    fn test_ivf_av1_vp8_vp9_and_raw_obu_ingest_and_inspect() {
        use std::num::NonZeroU32;

        use codec_av1::{
            obu::{Av1Obu, Av1ObuType, encode_av1_obus},
            seq::{
                Av1BitDepth, Av1ChromaSamplePosition, Av1ColorConfig, Av1Level, Av1Profile,
                Av1SequenceHeader, Av1Tier,
            },
        };
        use codec_vp8::frame::{
            Vp8Clamping, Vp8ColorSpace, Vp8Dimension, Vp8Frame, Vp8FrameHeader, Vp8FrameKind,
            Vp8KeyFrameHeader, Vp8Partition0Size, Vp8UpscaleFactor, Vp8Version,
        };
        use tokio_util::bytes::{BufMut, Bytes, BytesMut};
        use wire_codec::{
            WireEncode,
            cicp::{CicpColorPrimaries, CicpMatrixCoefficients, CicpTransferCharacteristics},
        };

        // 1. AV1 OBU raw stream + IVF(AV01)
        let seq_hdr = Av1SequenceHeader {
            seq_profile: Av1Profile::Main,
            still_picture: false,
            reduced_still_picture_header: false,
            seq_level_idx_0: Av1Level::try_new(8).unwrap(),
            seq_tier_0: Av1Tier::Main,
            initial_display_delay_minus_1_0: None,
            max_frame_width: NonZeroU32::new(640).unwrap(),
            max_frame_height: NonZeroU32::new(360).unwrap(),
            color_config: Av1ColorConfig {
                bit_depth: Av1BitDepth::Bit8,
                mono_chrome: false,
                color_description_present: true,
                color_primaries: CicpColorPrimaries::Bt709,
                transfer_characteristics: CicpTransferCharacteristics::Bt709,
                matrix_coefficients: CicpMatrixCoefficients::Bt709,
                color_range: false,
                subsampling_x: true,
                subsampling_y: true,
                chroma_sample_position: Av1ChromaSamplePosition::Unknown,
                separate_uv_delta_q: false,
            },
            film_grain_params_present: false,
        };
        let obu_seq = Av1Obu::try_from(&seq_hdr).unwrap();
        let obu_frame = Av1Obu::new(Av1ObuType::Frame, Bytes::from_static(&[0x00, 0x11, 0x22]));
        let raw_obus = encode_av1_obus(&[obu_seq.clone(), obu_frame.clone()]);

        let obu_session =
            AnalysisSession::from_bytes("sample.obu", raw_obus.clone(), None).unwrap();
        assert_eq!(obu_session.format, InputFormat::Av1Obu);
        assert_eq!(obu_session.frames.len(), 2);
        let seq_sub = obu_session
            .sub_units
            .iter()
            .find(|s| s.inspect_target == InspectTarget::Av1SequenceHeader)
            .expect("Av1SequenceHeader sub-unit");
        let seq_view = inspect_layer(
            &obu_session,
            obu_session
                .lineage_for_sub_unit(seq_sub.id)
                .layers
                .last()
                .unwrap(),
        )
        .unwrap();
        assert!(seq_view.error_message.is_none());

        // 2. IVF(VP80) container + keyframe WireInspect
        let kf_hdr = Vp8FrameHeader {
            version: Vp8Version::BicubicNormalLoop,
            show_frame: true,
            first_partition_size: Vp8Partition0Size::try_new(4).unwrap(),
            kind: Vp8FrameKind::Key(Vp8KeyFrameHeader {
                width: Vp8Dimension::try_new("width", 640).unwrap(),
                horizontal_scale: Vp8UpscaleFactor::None,
                height: Vp8Dimension::try_new("height", 360).unwrap(),
                vertical_scale: Vp8UpscaleFactor::None,
                color_space: Some(Vp8ColorSpace::YuvRec601),
                clamping: Some(Vp8Clamping::ClampRequired),
            }),
        };
        let vp8_frame = Vp8Frame::new(kf_hdr, Bytes::from_static(&[0x00, 0x00, 0x11, 0x22, 0xaa]))
            .unwrap()
            .encode_to_bytes()
            .unwrap();

        let mut ivf = BytesMut::new();
        ivf.extend_from_slice(b"DKIF");
        ivf.put_u16_le(0);
        ivf.put_u16_le(32);
        ivf.extend_from_slice(b"VP80");
        ivf.put_u16_le(640);
        ivf.put_u16_le(360);
        ivf.put_u32_le(30_000);
        ivf.put_u32_le(1_001);
        ivf.put_u32_le(2);
        ivf.put_u32_le(0);
        ivf.put_u32_le(vp8_frame.len() as u32);
        ivf.put_u64_le(0);
        ivf.extend_from_slice(&vp8_frame);
        ivf.put_u32_le(vp8_frame.len() as u32);
        ivf.put_u64_le(1);
        ivf.extend_from_slice(&vp8_frame);

        let vp8_session = AnalysisSession::from_bytes("clip.ivf", ivf.freeze(), None).unwrap();
        assert_eq!(vp8_session.format, InputFormat::Ivf);
        assert_eq!(vp8_session.summary.keyframe_count, 2);
        assert_eq!(vp8_session.frame_time(FrameId(1)).unwrap().micros(), 33_366);
        assert_eq!(vp8_session.packets[1].arrival_us, 33_366);
        assert_eq!(vp8_session.frames[0].kind.short_badge(), "KEY");
        let sample = export_sample_bytes(
            &vp8_session,
            ExportRange {
                start_frame: 1,
                end_frame: 1,
                snap_to_gop_idr: false,
            },
        )
        .unwrap();
        assert_eq!(&sample[24..28], &1u32.to_le_bytes());
        assert_eq!(
            AnalysisSession::from_bytes("slice.ivf", sample, None)
                .unwrap()
                .frames
                .len(),
            1
        );
        let vp8_view = inspect_layer(
            &vp8_session,
            vp8_session
                .lineage_for_frame(vp8_session.frames[0].id)
                .layers
                .last()
                .unwrap(),
        )
        .unwrap();
        assert!(vp8_view.error_message.is_none());
    }

    #[test]
    fn test_aac_adts_ingest_and_rtsp_sdp_text_inspect() {
        use tokio_util::bytes::Bytes;

        // 1. Two 9-byte AAC ADTS frames (48kHz stereo)
        let mut adts_buf = Vec::new();
        for _ in 0..2 {
            // Sync 0xFFF, MPEG-4, layer=0, protection_absent=1 -> 0xFF 0xF1
            // profile=1 (AAC-LC -> 01), sf_idx=3 (48kHz -> 0011), ch=2 -> 0x4C 0x80
            // frame_len = 9 -> bits: 0001_001 -> byte3|=0x00, byte4=0x01, byte5=0x3F
            adts_buf.extend_from_slice(&[0xff, 0xf1, 0x4c, 0x80, 0x01, 0x3f, 0xfc, 0xaa, 0xbb]);
        }
        let adts_session =
            AnalysisSession::from_bytes("audio.aac", Bytes::from(adts_buf), None).unwrap();
        assert_eq!(adts_session.format, InputFormat::AacAdts);
        assert_eq!(adts_session.frames.len(), 2);
        assert!(adts_session.frames[1].dts_ms > adts_session.frames[0].dts_ms);

        // 2. RTSP DESCRIBE + 200 OK with embedded SDP
        let sdp_body = "v=0\r\n\
o=- 0 0 IN IP4 127.0.0.1\r\n\
s=YAMS Test\r\n\
c=IN IP4 127.0.0.1\r\n\
t=0 0\r\n\
m=video 0 RTP/AVP 96\r\n\
a=rtpmap:96 H264/90000\r\n";
        let transcript = format!(
            "DESCRIBE rtsp://127.0.0.1:8554/live/test RTSP/1.0\r\nCSeq: 1\r\n\r\n\
RTSP/1.0 200 OK\r\nCSeq: 1\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{}",
            sdp_body.len(),
            sdp_body
        );
        let rtsp_session =
            AnalysisSession::from_bytes("session.rtsp", Bytes::from(transcript), None).unwrap();
        assert_eq!(rtsp_session.format, InputFormat::Rtsp);
        assert_eq!(rtsp_session.signaling.len(), 2);
        let res_sig = &rtsp_session.signaling[1];
        let sig_lineage = rtsp_session.lineage_for_signaling(res_sig.id);
        assert_eq!(sig_lineage.layers.len(), 2);

        let rtsp_view = inspect_layer(&rtsp_session, &sig_lineage.layers[0]).unwrap();
        assert!(rtsp_view.error_message.is_none());
        let sdp_view = inspect_layer(&rtsp_session, &sig_lineage.layers[1]).unwrap();
        assert!(sdp_view.error_message.is_none());
        assert!(!sdp_view.tree.nodes.is_empty());
    }

    #[test]
    fn test_pcap_cross_layer_lineage_stun_rtcp_rtp_and_seq_gap() {
        use tokio_util::bytes::{BufMut, BytesMut};

        fn wrap_eth_ipv4_udp(udp_payload: &[u8]) -> Vec<u8> {
            let mut out = Vec::new();
            // 14B Ethernet (IPv4 0x0800)
            out.extend_from_slice(&[0u8; 12]);
            out.extend_from_slice(&[0x08, 0x00]);
            // 20B IPv4 (UDP proto=17)
            let total_len = (20 + 8 + udp_payload.len()) as u16;
            out.extend_from_slice(&[0x45, 0x00]);
            out.extend_from_slice(&total_len.to_be_bytes());
            out.extend_from_slice(&[0, 1, 0, 0, 64, 17, 0, 0]);
            out.extend_from_slice(&[127, 0, 0, 1, 127, 0, 0, 1]);
            // 8B UDP
            let udp_len = (8 + udp_payload.len()) as u16;
            out.extend_from_slice(&5000u16.to_be_bytes());
            out.extend_from_slice(&5002u16.to_be_bytes());
            out.extend_from_slice(&udp_len.to_be_bytes());
            out.extend_from_slice(&[0, 0]);
            out.extend_from_slice(udp_payload);
            out
        }

        // STUN Binding Request (20B header)
        let mut stun = vec![0x00, 0x01, 0x00, 0x00, 0x21, 0x12, 0xa4, 0x42];
        stun.extend_from_slice(&[0xab; 12]);

        // Two RTP H.264 FU-A IDR fragments sharing timestamp 90000 (seq 10 and 11), plus seq 13 gap (missing 12)
        let rtp10 = vec![
            0x80, 0x60, 0x00, 10, 0x00, 0x01, 0x5f, 0x90, 0x12, 0x34, 0x56, 0x78, // RTP hdr
            0x7c, 0x85, 0x88, 0x84, // FU-A start IDR
        ];
        let rtp11 = vec![
            0x80, 0xe0, 0x00, 11, 0x00, 0x01, 0x5f, 0x90, 0x12, 0x34, 0x56,
            0x78, // Marker=1 same ts
            0x7c, 0x45, 0xaa, 0xbb, // FU-A end IDR
        ];
        let rtp13 = vec![
            0x80, 0xe0, 0x00, 13, 0x00, 0x01, 0x6b, 0x48, 0x12, 0x34, 0x56,
            0x78, // seq gap 11->13
            0x41, 0x9a, 0x22, 0x33, // Non-IDR
        ];

        let mut pcap = BytesMut::new();
        // Classic LE PCAP header (LINKTYPE_ETHERNET = 1)
        pcap.extend_from_slice(&[0xd4, 0xc3, 0xb2, 0xa1]);
        pcap.put_u16_le(2);
        pcap.put_u16_le(4);
        pcap.put_i32_le(0);
        pcap.put_u32_le(0);
        pcap.put_u32_le(65535);
        pcap.put_u32_le(1);

        for (idx, payload) in [stun.clone(), rtp10, stun, rtp11, rtp13]
            .into_iter()
            .enumerate()
        {
            let l2 = wrap_eth_ipv4_udp(&payload);
            pcap.put_u32_le(1000);
            pcap.put_u32_le((idx as u32) * 10_000);
            pcap.put_u32_le(l2.len() as u32);
            pcap.put_u32_le(l2.len() as u32);
            pcap.extend_from_slice(&l2);
        }

        let session = AnalysisSession::from_bytes("capture.pcap", pcap.freeze(), None).unwrap();
        assert_eq!(session.format, InputFormat::Pcap);
        assert_eq!(session.packets.len(), 5);
        assert_eq!(session.signaling.len(), 2); // STUN
        assert!(session.diagnostics.iter().any(|d| d.code == "RTP_SEQ_GAP"));

        // Verify FU-A packets 10 & 11 reassembled into 1 Keyframe linked to 2 PacketIds
        let key_frame = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .expect("reassembled H264 IDR keyframe");
        assert_eq!(key_frame.packet_ids.len(), 2);
        assert_eq!(session.frame_byte_len(key_frame.id), 32);
        assert_eq!(session.frame_spans(key_frame.id).count(), 2);
        assert_eq!(session.frame_time(key_frame.id).unwrap().ticks, 90_000);
        assert_eq!(
            session.anchor_at_offset(session.signaling[1].byte_range.start),
            Some(EntityAnchor::Signaling(session.signaling[1].id))
        );
        assert_eq!(
            session.anchor_at_offset(session.packets[1].byte_range.end),
            None
        );
        let stack = session.resolve_lineage(EntityAnchor::Frame(key_frame.id));
        let view = inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
        assert_eq!(view.raw_bytes.as_ref(), &[0x65, 0x88, 0x84, 0xaa, 0xbb]);
        assert!(
            matches!(view.backing, ByteBacking::Reassembled { source_ranges, .. } if source_ranges.len() == 2)
        );

        // Verify WireInspect on STUN signaling + RTP H264 packet
        let stun_view = inspect_layer(
            &session,
            session
                .lineage_for_signaling(session.signaling[0].id)
                .layers
                .first()
                .unwrap(),
        )
        .unwrap();
        assert!(stun_view.error_message.is_none());

        let rtp_pkt_lineage = session.lineage_for_packet(key_frame.packet_ids[0]);
        let rtp_view = inspect_layer(&session, &rtp_pkt_lineage.layers[0]).unwrap();
        assert!(rtp_view.error_message.is_none());
    }
}
