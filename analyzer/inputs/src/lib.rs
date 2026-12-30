//! Built-in recording readers and analysis providers. The host owns the
//! immutable session and all cross-source navigation.
pub use analyzer_core::*;
mod audio;
pub use audio::{DemuxedAudio, DemuxedRecord, effective_audio_config};
pub mod builder;
pub mod codecs;
pub mod formats;
#[cfg(test)]
mod http_tests;
#[cfg(test)]
mod presentation_tests;
pub mod protocols;
#[cfg(test)]
mod schema_tests;
pub mod syntax;
mod video;
pub use builder::SessionBuilder;
pub use syntax::{HttpPartKind, targets, units};
pub use video::{
    AvcUnit, DemuxedVideo, VideoInput, VideoRecord, Vp9Restart, av1_signal, av2_signal, avc_units,
    h26x_signal, hevc_unit_bytes, indexed_prores_header, indexed_video_color, prores_framing,
    prores_signal, supports_avc_preview_format, vp9_signal,
};
pub mod demo;
pub use detect::detect_format;
pub use ingest::detect;
pub mod doctor;
pub use doctor::{DoctorConfig, StreamDoctor, group_diagnostics};
pub mod export;
mod index;
mod indexing;
pub mod ingest;
pub mod inspect;
pub mod model;
#[path = "lineage.rs"]
mod resolve;
pub use index::analyzers;
pub use index::parameters::{ParameterChange, ParameterOutcome, ParameterPhase};
pub use index::references::{
    DecoderParameters, ParameterActivation, ParameterCoverage, ParameterDeclaration, ParameterKind,
    RtpParameterDelivery, RtpParameterRecord, RtpParameterSource, RtpRecordKind,
};
pub use index::video::{record_actions_compatible, record_preview_compatible};
pub use ingest::ivf::IvfSession;
pub use ingest::matroska::{MatroskaSample, MatroskaSession};
pub use ingest::mp4::{Movie, MovieInventory, Mp4VideoEdit, Mp4VideoProjection};
pub use ingest::ogg::{OggSession, OggStream};
pub use ingest::{SampleFraming, requires_separate_alpha};
pub use model::{Av2OperatingPoint, InputOptions, Inputs, VvcOperatingPoint};

#[cfg(test)]
mod tests {
    use wire_codec::{BitHit, BitPos, SyntaxValue};

    use super::*;

    #[test]
    fn ingest_errors_keep_parser_sources_and_safe_offsets() {
        use codec_aac::errors::AACCodecError;
        use flv_formats::errors::FLVError;
        use tokio_util::bytes::Bytes;
        use yams_diagnostics::find_source;

        let failed = |format, bytes: &'static [u8]| {
            let input = ByteSource::from_bytes("PRIVATE", Bytes::from_static(bytes));
            let error = ingest::ingest_source(&input, format).unwrap_err();
            assert!(!error.public_message().contains("PRIVATE"));
            error
        };
        let sdp = failed(crate::formats::SDP, b"v=0\r\ns=PRIVATE\xff");
        assert_eq!(
            find_source::<std::str::Utf8Error>(&sdp)
                .unwrap()
                .valid_up_to(),
            14
        );
        assert!(
            sdp.public_message()
                .contains("sdp.invalid_utf8 byte_offset=14")
        );
        let aac = failed(crate::formats::ADTS, b"\xff\xf1\x3c\x80\x00\xff\xfc");
        assert!(matches!(
            find_source::<AACCodecError>(&aac),
            Some(AACCodecError::UnknownAACSamplingFrequencyIndex(15))
        ));
        assert!(
            aac.public_message()
                .contains("aac.frequency_index index=15")
        );
        let flv = failed(crate::formats::FLV, b"BADPRIVATE123");
        assert!(
            matches!(find_source::<FLVError>(&flv), Some(FLVError::UnknownSignature(b)) if b == b"BAD")
        );
        assert!(flv.public_message().contains("flv.signature"));
        assert!(matches!(
            failed(crate::formats::FLV, b"FLV"),
            AnalyzerError::ShortHeader {
                format: "FLV",
                needed: 9,
                available: 3
            }
        ));
        assert!(matches!(
            failed(crate::formats::PCAP_NG, b"PRIVATE12345"),
            AnalyzerError::InvalidMagic("PCAPNG")
        ));
        assert!(matches!(
            failed(crate::formats::PCAP_NG, b"PRIVATE"),
            AnalyzerError::ShortHeader {
                format: "PCAPNG",
                needed: 12,
                available: 7
            }
        ));
    }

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
            inspect_target: HttpPartKind::Request.wire().target,
            wire: Some(WireRecord {
                kind: HttpPartKind::Request.wire(),
                chunk_number: None,
                bytes: tokio_util::bytes::Bytes::from_static(
                    b"GET /?token=secret HTTP/1.1\r\n\r\n",
                ),
                data_range: 0..0,
                media: Vec::new(),
            }),
        };
        let serialized = serde_json::to_value(&event).unwrap();
        assert!(serialized.get("http").is_none());
        assert!(!format!("{event:?}").contains("secret"));
        let decoded: TransportEvent = serde_json::from_value(serialized).unwrap();
        assert_eq!(decoded.inspect_target, event.inspect_target);
        assert!(decoded.wire.is_none());
        assert!(decoded.no_bytes_reason().is_some());
    }

    fn push_flv_chunk(
        draft: &mut ingest::IngestDraft,
        payload: &[u8],
        media_range: std::ops::Range<usize>,
    ) -> WireRecord {
        let mut wire = format!("{:x}\r\n", payload.len()).into_bytes();
        let data_range = wire.len()..wire.len() + payload.len();
        wire.extend_from_slice(payload);
        wire.extend_from_slice(b"\r\n");
        let http = WireRecord {
            kind: HttpPartKind::Chunk.wire(),
            chunk_number: Some(1),
            bytes: wire.into(),
            media: vec![WireMediaMapping {
                wire_start: data_range.end - media_range.len(),
                source: media_range,
            }],
            data_range,
        };
        draft.transport.push(TransportEvent {
            id: TransportId(0),
            index: 0,
            timestamp_us: 0,
            direction: "Rx".into(),
            protocol: "HTTP".into(),
            summary: "Chunk #1".into(),
            byte_range: 0..0,
            inspect_target: HttpPartKind::Chunk.wire().target,
            wire: Some(http.clone()),
        });
        http
    }

    #[test]
    fn transport_chunk_links_newly_completed_tags_without_rewriting_older_snapshots() {
        let bytes = demo::build_demo_flv_bytes();
        let whole = crate::Inputs::from_bytes("demo.flv", bytes.clone(), None).unwrap();
        let first = whole.packets[0].byte_range.clone();
        let second = whole.packets[1].byte_range.clone();
        let boundary = second.start + 3;

        // The first HTTP chunk includes an extended FLV header, one complete
        // tag and the first three bytes of a tag still being reconstructed.
        let mut payload = bytes[..9].to_vec();
        payload[5..9].copy_from_slice(&11u32.to_be_bytes());
        payload.extend_from_slice(b"ex");
        payload.extend_from_slice(&bytes[9..boundary]);
        let id = TransportId(0);
        let mut draft = ingest::IngestDraft {
            container_header_range: Some(0..9),
            ..Default::default()
        };
        let http = push_flv_chunk(&mut draft, &payload, first.start..boundary);
        let data_range = http.data_range.clone();
        let mut builder = SessionBuilder::new(crate::formats::FLV, SessionOrigin::Reconstructed);
        let mut tags = ingest::flv::FlvTagIndexer::default();
        let mut append = |range: std::ops::Range<usize>| {
            tags.push_tag(&mut draft, &bytes.slice(range.clone()), range.start)
                .unwrap();
            builder
                .snapshot_appended(
                    ByteSource::from_bytes("live", bytes.slice(..range.end + 4)),
                    &mut draft,
                )
                .unwrap()
        };
        let old = append(first.clone());
        let new = append(second);
        assert_eq!(new.append_base_revision(), Some(old.revision));
        assert!(old.transport_packet_ranges(id).eq(std::iter::once(0..1)));
        assert!(new.transport_packet_ranges(id).eq(std::iter::once(0..2)));
        assert_eq!(new.transport_packets(id).count(), 2);
        assert_eq!(new.transport_packet_ranges(TransportId(1)).next(), None);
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
        assert!(view.expand_transport_packet(&old, packet));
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
        assert!(!view.expand_transport_packet(&new, packet));
        assert!(!view.expand_transport_packet(&new, fragment));
        assert!(!view.expand_transport_packet(&new, delimiter));
        assert_eq!(view.tree.preorder_ids(), order);
        assert_eq!(
            new.with_origin(SessionOrigin::Recording)
                .transport_packet_ranges(id)
                .next(),
            None
        );
    }

    fn push_video_tag(flv: &mut Vec<u8>, timestamp: u8, header: &[u8], payload: &[u8]) {
        let size = u8::try_from(header.len() + payload.len()).unwrap();
        flv.extend_from_slice(&[9, 0, 0, size, 0, 0, timestamp, 0, 0, 0, 0]);
        flv.extend_from_slice(header);
        flv.extend_from_slice(payload);
        flv.extend_from_slice(&(11 + u32::from(size)).to_be_bytes());
    }

    #[test]
    fn empty_flv_video_config_is_reported_at_the_end_of_its_tag() {
        use wire_codec::NodeStatus;

        for header in [b"\x17\0\0\0\0", b"\x90avc1", b"\x90hvc1", b"\x90av01"] {
            let mut file = b"FLV\x01\x01\0\0\0\x09\0\0\0\0".to_vec();
            push_video_tag(&mut file, 0, header, &[]);
            let session = crate::Inputs::from_bytes("empty.flv", file.into(), None).unwrap();
            let frame = &session.frames[0];
            assert_eq!(frame.kind, FrameKind::Config);
            assert!(frame.is_corrupted, "{header:?}");
            assert_eq!(frame.payload_range, 29..29);
            assert!(session.diagnostics.iter().any(|issue| {
                issue.code == "CORRUPTED_FRAME"
                    && issue.frame_id == Some(frame.id)
                    && issue.detail.contains("missing decoder configuration")
            }));
            let stack = session.resolve_lineage(EntityAnchor::Packet(frame.packet_ids[0]));
            let view = inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
            assert!(view.error_message.is_some(), "{header:?}");
            assert!(view.tree.diagnostics.iter().any(|diagnostic| {
                diagnostic.span.byte_range() == (16..16)
                    && view.tree.get(diagnostic.node_id).unwrap().status == NodeStatus::Truncated
            }));
            if frame.codec == crate::codecs::AVC {
                let version = view.tree.find_by_path("configuration_version").unwrap();
                assert_eq!(version.status, NodeStatus::Truncated);
                assert_eq!(version.span.byte_range(), 16..16);
            }
        }
    }

    #[test]
    fn empty_flv_placeholders_signaling_and_filtered_payloads_are_not_config_errors() {
        let mut file = b"FLV\x01\x05\0\0\0\x09\0\0\0\0".to_vec();
        // Empty AAC sequence header, AVC end of sequence and both seek command forms.
        file.extend_from_slice(b"\x08\0\0\x02\0\0\0\0\0\0\0\xaf\0\0\0\0\x0d");
        push_video_tag(&mut file, 1, b"\x17\x02\0\0\0", &[]);
        push_video_tag(&mut file, 2, b"\xd0\0", &[]);
        push_video_tag(&mut file, 3, b"\x57\0\0\0\0\0", &[]);
        // One selective encryption filter followed by an AVC sequence header.
        let filtered = file.len();
        push_video_tag(&mut file, 4, b"\x01\x02\0\x02SE\0\0\x01\0\x17\0\0\0\0", &[]);
        file[filtered] |= 0x20;
        let session = crate::Inputs::from_bytes("other.flv", file.into(), None).unwrap();
        assert_eq!(session.frames.len(), 5);
        assert_eq!(session.frames[0].codec, crate::codecs::AAC);
        assert_eq!(session.frames[1].kind, FrameKind::Signaling);
        assert_eq!(session.frames[2].kind, FrameKind::Signaling);
        assert_eq!(session.frames[3].kind, FrameKind::Signaling);
        assert!(session.frames[3].summary.contains("StartSeek"));
        assert_eq!(session.frames[4].kind, FrameKind::Config);
        for frame in &session.frames {
            assert!(!frame.is_corrupted);
            let stack = session.resolve_lineage(EntityAnchor::Packet(frame.packet_ids[0]));
            let view = inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
            assert_eq!(view.error_message, None);
        }
    }

    fn push_avc_nalus(file: &mut Vec<u8>, units: &[&[u8]]) {
        let mut payload = Vec::new();
        for unit in units {
            payload.extend_from_slice(&(unit.len() as u32).to_be_bytes());
            payload.extend_from_slice(unit);
        }
        push_video_tag(file, 0, b"\x17\x01\0\0\0", &payload);
    }

    fn assert_video_packet_offsets(
        flv: Vec<u8>,
        codec: CodecKind,
        widths: &[usize],
    ) -> AnalysisSession {
        let source = ByteSource::from_bytes("video.flv", flv.into());
        let mut draft = ingest::flv::ingest_flv(&source).unwrap();
        let bytes = source.as_slice();
        let http = push_flv_chunk(&mut draft, bytes, 13..bytes.len());
        let session = SessionBuilder::new(crate::formats::FLV, SessionOrigin::Reconstructed)
            .snapshot(source, &mut draft)
            .unwrap();
        assert_eq!(session.packets.len(), 2 * widths.len());
        let transport = session.resolve_lineage(EntityAnchor::Transport(TransportId(0)));
        let mut chunk = inspect_lineage_node(&session, transport.active_node().unwrap()).unwrap();
        assert!(chunk.tree.find_by_path("nalu_length").is_none());

        // Each coded tag follows its own config. Expand newest first to catch
        // accidental use of the track's final configuration for older packets.
        for (i, &width) in widths.iter().enumerate().rev() {
            let packet = &session.packets[2 * i + 1];
            let frame = session.frame(packet.frame_id.unwrap()).unwrap();
            assert_eq!(frame.codec, codec);
            assert_eq!(session.sample_nalu_length_size(frame.id), Some(width as u8));
            let config = session.packets[2 * i].frame_id.unwrap();
            assert_eq!(session.sample_nalu_length_size(config), None);
            let units = session.sub_units_of(frame.id);
            assert_eq!(units.len(), 2);
            // 11 bytes of FLV tag header + 5 bytes of AVC or Enhanced video header.
            let mut cursor = packet.byte_range.start + 16;
            for unit in &units {
                assert_eq!(unit.byte_range.start, cursor + width);
                cursor = unit.byte_range.end;
            }
            assert_eq!(cursor, packet.byte_range.end);
            let lineage = session.resolve_lineage(EntityAnchor::Packet(packet.id));
            let node = lineage.active_node().unwrap();
            assert_eq!(node.target, crate::targets::FLV_TAG);
            let tag = inspect_lineage_node(&session, node).unwrap();
            let offset = packet.byte_range.start;
            let chunk_offset = http.data_range.start + offset;
            let packet_node = chunk
                .transport_packet_nodes()
                .find(|&(_, id)| id == packet.id)
                .unwrap()
                .0;
            let before = chunk.tree.nodes.len();
            assert!(chunk.expand_transport_packet(&session, packet_node));

            for (nodes, base) in [
                (&tag.tree.nodes[..], 0),
                (&chunk.tree.nodes[before..], chunk_offset),
            ] {
                let mut lengths = nodes.iter().filter(|n| n.name() == "nalu_length");
                let mut types = nodes.iter().filter(|n| n.name() == "nal_unit_type");
                for unit in &units {
                    let start = base + unit.byte_range.start - offset;
                    let length = lengths.next().unwrap();
                    assert_eq!(length.span.byte_range(), start - width..start);
                    assert_eq!(
                        length.value,
                        SyntaxValue::UInt(unit.byte_range.len() as u64)
                    );
                    let header = types.next().unwrap();
                    let (bit, nal_type) = match &unit.kind {
                        SubUnitKind::Tagged {
                            schema: crate::units::HEVC_NALU,
                            code: nal_type,
                        } => (1, *nal_type),
                        SubUnitKind::Tagged {
                            schema: crate::units::H264_NALU,
                            code: nal_type,
                        } => (3, *nal_type),
                        other => panic!("expected a video NAL, got {other:?}"),
                    };
                    assert_eq!(header.value, SyntaxValue::UInt(u64::from(nal_type)));
                    assert_eq!(header.span.start, BitPos::new(start as u32, bit));
                    assert_eq!(header.span.byte_range(), start..start + 1);
                }
                assert!(lengths.next().is_none());
                assert!(types.next().is_none());
            }
        }
        session
    }

    #[test]
    fn enhanced_flv_only_installs_checked_sequences_and_uses_the_bitstream_for_restart() {
        let mut file = b"FLV\x01\x01\0\0\0\x09\0\0\0\0".to_vec();
        let config = [0x81, 0, 0x1c, 0, 0x0a, 4, 0x18, 0, 0, 0x11];
        let mut bad = config;
        bad[2] = 0x0c;
        push_video_tag(&mut file, 0, b"\x90av01", &config);
        push_video_tag(&mut file, 1, b"\xa3av01", &[0x32, 1, 0x30]);
        push_video_tag(&mut file, 2, b"\x90av01", &bad);
        push_video_tag(&mut file, 3, b"\x93av01", &[0x32, 1, 0x10]);
        let s = crate::Inputs::from_bytes("switch.flv", file.into(), None).unwrap();
        assert_eq!(
            s.tracks[0].decoder_config.as_deref(),
            Some(config.as_slice())
        );
        assert_eq!(s.frames[1].kind, FrameKind::VideoKey);
        assert!(s.frames[2].is_corrupted);
        assert_eq!(s.frames[3].kind, FrameKind::VideoDelta);
        assert_eq!(s.frames[3].gop_index, 1);
        let unit = s.sub_units_of(FrameId(2))[0];
        let stack = s.resolve_lineage(EntityAnchor::SubUnit(unit.id));
        let view = inspect_lineage_node(&s, stack.active_node().unwrap()).unwrap();
        assert_eq!(view.raw_bytes.as_ref(), bad);
        assert!(view.error_message.unwrap().contains("mono_chrome"));
    }

    #[test]
    fn enhanced_flv_indexes_config_and_coded_obus_at_their_wire_offsets() {
        use codec_av1::av1c::Av1CodecConfigurationRecord;
        use tokio_util::bytes::Bytes;
        use wire_codec::WireEncode;
        let config = Av1CodecConfigurationRecord {
            config_obus: Bytes::from_static(&[0x7a, 1, 0]),
            ..Default::default()
        }
        .encode_to_bytes()
        .unwrap();
        let mut file = b"FLV\x01\x01\0\0\0\x09\0\0\0\0".to_vec();
        push_video_tag(&mut file, 0, b"\x90av01", &config);
        push_video_tag(&mut file, 1, b"\x93av01", &[0x12, 0, 0x32, 2, 0, 0]);
        let session = crate::Inputs::from_bytes("av1.flv", file.into(), None).unwrap();
        let units = session.sub_units_of(FrameId(0));
        assert_eq!(units[0].inspect_target, crate::targets::AV1_CONFIG);
        let stack = session.resolve_lineage(EntityAnchor::SubUnit(units[0].id));
        let config_view = inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
        assert_eq!(
            config_view
                .tree
                .find_by_path("obu[0]")
                .unwrap()
                .span
                .byte_range(),
            4..7
        );
        for (frame, types) in [(FrameId(0), &[15][..]), (FrameId(1), &[2, 6][..])] {
            let stack = session.resolve_lineage(EntityAnchor::Frame(frame));
            let tag = stack.slots[0].active_node().unwrap();
            let view = inspect_lineage_node(&session, tag).unwrap();
            assert_eq!(view.error_message, None);
            let units = session.sub_units_of(frame);
            let obus = units
                .iter()
                .filter(|u| {
                    matches!(
                        u.kind,
                        SubUnitKind::Tagged {
                            schema: crate::units::AV1_OBU,
                            ..
                        }
                    )
                })
                .collect::<Vec<_>>();
            assert_eq!(obus.len(), types.len());
            for (i, unit) in obus.iter().enumerate() {
                assert_eq!(
                    unit.kind,
                    SubUnitKind::Tagged {
                        schema: crate::units::AV1_OBU,
                        code: types[i]
                    }
                );
                let local = view
                    .tree
                    .find_by_path(&format!("obu[{i}]"))
                    .unwrap()
                    .span
                    .byte_range();
                assert_eq!(
                    unit.byte_range,
                    tag.byte_range.start + local.start..tag.byte_range.start + local.end
                );
            }
        }
    }

    #[test]
    fn flv_and_lazy_http_inspection_follow_midstream_avcc_prefix_changes() {
        let demo =
            crate::Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
        let video = demo
            .tracks
            .iter()
            .find(|t| t.codec == crate::codecs::AVC)
            .unwrap();
        let mut avcc = video.decoder_config.as_ref().unwrap().to_vec();
        let mut flv = b"FLV\x01\x01\0\0\0\x09\0\0\0\0".to_vec();
        let widths = [1, 2, 4];
        for (i, &width) in widths.iter().enumerate() {
            let timestamp = (40 * i) as u8;
            avcc[4] = 0xfc | (width as u8 - 1);
            push_video_tag(&mut flv, timestamp, b"\x17\0\0\0\0", &avcc);
            let mut body = Vec::new();
            for nalu in [b"\x09\xf0".as_slice(), b"\x65\x88\x84\x21\xa0"] {
                body.extend_from_slice(&(nalu.len() as u32).to_be_bytes()[4 - width..]);
                body.extend_from_slice(nalu);
            }
            push_video_tag(&mut flv, timestamp, b"\x17\x01\0\0\0", &body);
        }
        assert_video_packet_offsets(flv, crate::codecs::AVC, &widths);
    }

    #[test]
    fn pps_drilldown_uses_the_sps_in_its_own_configuration_record() {
        use codec_h264::{
            avc_decoder_configuration_record::AvcDecoderConfigurationRecord, nalu::NalUnit,
            sps::chroma_format_idc::ChromaFormatIdc,
        };
        use wire_codec::{BitEncode, BitWrite, MsbBitWriter, WireDecode, WireEncode};

        let demo =
            crate::Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
        let bytes = demo
            .tracks
            .iter()
            .find(|t| t.codec == crate::codecs::AVC)
            .unwrap()
            .decoder_config
            .clone()
            .unwrap();
        let mut record = AvcDecoderConfigurationRecord::decode_exact(bytes).unwrap();
        let sps = &mut record.sequence_parameter_sets[0].parameter_set;
        let pps = &mut record.picture_parameter_sets[0].parameter_set;
        pps.more_data = None;
        let mut file = b"FLV\x01\x01\0\0\0\x09\0\0\0\0".to_vec();
        // Both records reuse the same IDs, but have different scaling list counts.
        for (chroma, count) in [
            (ChromaFormatIdc::Chroma420, 8),
            (ChromaFormatIdc::Chroma444, 12),
        ] {
            let profile = sps.profile_idc_related.as_mut().unwrap();
            profile.chroma_format_idc = chroma;
            profile.separate_colour_plane_flag = (count == 12).then_some(false);
            let sps_bytes = NalUnit::from(&*sps).encode_to_bytes().unwrap();
            let mut w = MsbBitWriter::new();
            pps.encode_bits(&mut w).unwrap();
            w.write_bit(true);
            w.write_bit(true);
            w.write_bits(count, 0).unwrap();
            w.write_se(2).unwrap();
            w.write_rbsp_trailing_bits();
            let pps_bytes = [&[0x68][..], &w.into_ebsp_bytes()].concat();
            let mut avcc = vec![1, 100, 0, 31, 0xff, 0xe1];
            avcc.extend_from_slice(&(sps_bytes.len() as u16).to_be_bytes());
            avcc.extend_from_slice(&sps_bytes);
            avcc.push(1);
            avcc.extend_from_slice(&(pps_bytes.len() as u16).to_be_bytes());
            avcc.extend_from_slice(&pps_bytes);
            push_video_tag(&mut file, 0, b"\x17\0\0\0\0", &avcc);
        }
        let session = crate::Inputs::from_bytes("pps.flv", file.into(), None).unwrap();
        for i in [1, 0] {
            let pps = session
                .sub_units_of(session.frames[i].id)
                .into_iter()
                .find(|u| u.inspect_target == crate::targets::H264_PPS)
                .unwrap();
            let lineage = session.resolve_lineage(EntityAnchor::SubUnit(pps.id));
            let view = inspect_lineage_node(&session, lineage.active_node().unwrap()).unwrap();
            assert_eq!(view.target, crate::targets::H264_PPS);
            assert_eq!(view.error_message, None);
            assert_eq!(
                view.tree
                    .find_by_path("second_chroma_qp_index_offset")
                    .unwrap()
                    .value,
                SyntaxValue::Int(2)
            );
        }
    }

    #[test]
    fn slice_context_is_bound_to_nal_order_across_tags_and_lazy_http() {
        use codec_h264::{
            avc_decoder_configuration_record::AvcDecoderConfigurationRecord, nalu::NalUnit,
        };
        use wire_codec::{WireDecode, WireEncode};

        let sample =
            crate::Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
        let bytes = sample
            .tracks
            .iter()
            .find(|t| t.codec == crate::codecs::AVC)
            .unwrap()
            .decoder_config
            .clone()
            .unwrap();
        let mut config = AvcDecoderConfigurationRecord::decode_exact(bytes).unwrap();
        let sps = &mut config.sequence_parameter_sets[0].parameter_set;
        sps.log2_max_frame_num_minus4 = 0;
        sps.pic_order_cnt_type = 2;
        sps.log2_max_pic_order_cnt_lsb_minus4 = None;
        let pps = &mut config.picture_parameter_sets[0].parameter_set;
        pps.pic_init_qp_minus26 = 0;
        pps.deblocking_filter_control_present_flag = true;
        pps.redundant_pic_cnt_present_flag = false;
        // Both IDRs reference PPS 0, with frame_num = 0, idr_pic_id = 0,
        // slice_qp_delta = 0 and disable_deblocking_filter_idc = 1.
        let short: &[u8] = &[0x65, 0xb8, 0x4a, 0x80];
        let long: &[u8] = &[0x65, 0xb8, 0x04, 0xa8];
        let mut file = b"FLV\x01\x01\0\0\0\x09\0\0\0\0".to_vec();
        // Same timestamp throughout. A future avcC must never supply missing state.
        push_avc_nalus(&mut file, &[short]);
        push_video_tag(
            &mut file,
            0,
            b"\x17\0\0\0\0",
            &config.encode_to_bytes().unwrap(),
        );
        push_avc_nalus(&mut file, &[short]);
        let sps = &mut config.sequence_parameter_sets[0].parameter_set;
        sps.log2_max_frame_num_minus4 = 4;
        let updated = NalUnit::from(&*sps).encode_to_bytes().unwrap();
        push_avc_nalus(&mut file, &[short, &updated, long]);
        push_avc_nalus(&mut file, &[long]);
        config.sequence_parameter_sets[0]
            .parameter_set
            .log2_max_frame_num_minus4 = 0;
        config.picture_parameter_sets[0]
            .parameter_set
            .pic_init_qp_minus26 = 3;
        push_video_tag(
            &mut file,
            0,
            b"\x17\0\0\0\0",
            &config.encode_to_bytes().unwrap(),
        );
        push_avc_nalus(&mut file, &[short]);

        let source = ByteSource::from_bytes("slices.flv", file.into());
        let mut draft = ingest::flv::ingest_flv(&source).unwrap();
        let http = push_flv_chunk(&mut draft, source.as_slice(), 13..source.len());
        let session = SessionBuilder::new(crate::formats::FLV, SessionOrigin::Reconstructed)
            .snapshot(source, &mut draft)
            .unwrap();
        // All tags have the same timestamp. Late avcC records cannot
        // repair a missing PPS, and conflicting slices cannot seed the DPB.
        for (id, stage, message, code) in [
            (
                FrameId(0),
                "references.avc_slice",
                "PPS",
                "h264.missing_pps",
            ),
            (
                FrameId(3),
                "references.avc_picture",
                "inconsistent",
                "h264.syntax",
            ),
        ] {
            let error = session.reference_error(id).unwrap();
            assert!(error.to_string().contains(message));
            assert!(
                yams_diagnostics::find_source::<codec_h264::errors::H264CodecError>(error)
                    .is_some()
            );
            let report = yams_diagnostics::DiagnosticReport::capture(error);
            assert_eq!(report.frames()[0].operation(), stage);
            assert_eq!(report.code(), code);
        }
        for i in [2, 4, 6] {
            let picture = session.picture_references(FrameId(i)).unwrap();
            assert!(picture.is_reference);
            assert_eq!(
                picture.details,
                PictureDetails::FrameNumber {
                    frame_num: 0,
                    prediction_poc: 0,
                }
            );
            assert_eq!(picture.poc, 0);
        }
        let stack = session.resolve_lineage(EntityAnchor::Transport(TransportId(0)));
        let mut chunk = inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
        for (i, expected) in [
            (6, &[(4, 29)][..]),
            (4, &[(8, 26)][..]),
            (3, &[(4, 26), (8, 26)][..]),
            (2, &[(4, 26)][..]),
            (0, &[][..]),
        ] {
            let packet = &session.packets[i];
            let stack = session.resolve_lineage(EntityAnchor::Packet(packet.id));
            let tag = inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
            let node = chunk
                .transport_packet_nodes()
                .find(|&(_, id)| id == packet.id)
                .unwrap()
                .0;
            let before = chunk.tree.nodes.len();
            assert!(chunk.expand_transport_packet(&session, node));
            let offset = http.data_range.start + packet.byte_range.start;
            let fields = |nodes: &[wire_codec::SyntaxNode]| {
                let widths = nodes
                    .iter()
                    .filter(|n| n.name() == "frame_num")
                    .map(|n| n.span.effective_bits);
                let qps =
                    nodes
                        .iter()
                        .filter(|n| n.name() == "slice_qp_y")
                        .map(|n| match n.value {
                            SyntaxValue::Int(qp) => qp,
                            _ => panic!("expected derived QP"),
                        });
                widths.zip(qps).collect::<Vec<_>>()
            };
            assert_eq!(fields(&tag.tree.nodes), expected, "tag {i}");
            assert_eq!(
                fields(&chunk.tree.nodes[before..]),
                expected,
                "HTTP packet {i}"
            );
            let slices = session
                .sub_units_of(packet.frame_id.unwrap())
                .into_iter()
                .filter(|s| s.inspect_target == crate::targets::H264_NALU);
            for (index, slice) in slices.enumerate() {
                let stack = session.resolve_lineage(EntityAnchor::SubUnit(slice.id));
                let view = inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
                assert!(view.tree.find_by_path("pic_parameter_set_id").is_some());
                if i == 0 {
                    assert!(view.tree.find_by_path("frame_num").is_none());
                    continue;
                }
                assert_eq!(fields(&view.tree.nodes), [expected[index]]);
                let field = view.tree.find_by_path("frame_num").unwrap();
                let absolute = field.span.shifted_bytes(
                    (offset + slice.byte_range.start - packet.byte_range.start) as u32,
                );
                let BitHit::Node(hit) = chunk.tree.node_at_bit(absolute.start) else {
                    panic!("expected frame_num")
                };
                assert_eq!(chunk.tree.get(hit).unwrap().name(), "frame_num");
                assert_eq!(chunk.tree.get(hit).unwrap().span, absolute);
            }
        }
    }

    #[test]
    fn avc_sei_timing_follows_sps_replacement_in_flv_and_lazy_http() {
        // libx264 64x64 at 25 fps, 200k CBR, 400k VBV, pic-struct=1.
        // GOP 12 and 120 both use SPS 0, with 9- and 12-bit CPB delays.
        let mut sps = [
            0x67, 0x64, 0, 0x0b, 0xac, 0xd9, 0x44, 0x26, 0xc0, 0x44, 0, 0, 3, 0, 4, 0, 0, 3, 0,
            0xc9, 0x81, 0x80, 0x0c, 0x35, 0, 0x18, 0x6b, 0x9a, 0x0c, 3, 0xe2, 0x85, 0x32, 0xc0,
        ];
        let mut file = b"FLV\x01\x01\0\0\0\x09\0\0\0\0".to_vec();
        push_avc_nalus(&mut file, &[&sps]);
        push_avc_nalus(&mut file, &[&[6, 1, 3, 1, 8, 4, 0x80]]);
        sps[28] = 0xcc;
        push_avc_nalus(&mut file, &[&sps, &[6, 1, 3, 0, 0x21, 0, 0x80]]);

        let source = ByteSource::from_bytes("timing.flv", file.into());
        let mut draft = ingest::flv::ingest_flv(&source).unwrap();
        let http = push_flv_chunk(&mut draft, source.as_slice(), 13..source.len());
        let session = SessionBuilder::new(crate::formats::FLV, SessionOrigin::Reconstructed)
            .snapshot(source, &mut draft)
            .unwrap();
        let inspect = |anchor| {
            let stack = session.resolve_lineage(anchor);
            inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap()
        };
        let mut chunk = inspect(EntityAnchor::Transport(TransportId(0)));
        // Inspect newest first, including an in-band SPS in the same FLV tag.
        for (i, width) in [(2, 12), (1, 9)] {
            let packet = &session.packets[i];
            let units = session.sub_units_of(packet.frame_id.unwrap());
            let sei = units.last().unwrap();
            let nal = inspect(EntityAnchor::SubUnit(sei.id));
            let tag = inspect(EntityAnchor::Packet(packet.id));
            let node = chunk
                .transport_packet_nodes()
                .find(|&(_, id)| id == packet.id)
                .unwrap()
                .0;
            assert!(chunk.expand_transport_packet(&session, node));
            for (view, start) in [
                (&nal, 0),
                (&tag, sei.byte_range.start - packet.byte_range.start),
                (&chunk, http.data_range.start + sei.byte_range.start),
            ] {
                // One NAL header byte, then payload_type and payload_size.
                let payload = (start + 3) as u32;
                for (bit, name, len, value) in [
                    (0, "cpb_removal_delay", width, 2),
                    (width, "dpb_output_delay", 7, 8),
                ] {
                    let pos = BitPos::from_total_bits(payload, bit);
                    let BitHit::Node(id) = view.tree.node_at_bit(pos) else {
                        panic!("missing {name} at {pos}");
                    };
                    let n = view.tree.get(id).unwrap();
                    assert_eq!(n.name(), name);
                    assert_eq!(n.span.start, pos);
                    assert_eq!(n.span.effective_bits, len as u32);
                    assert_eq!(n.value, SyntaxValue::UInt(value));
                }
            }
        }
    }

    #[test]
    fn repeated_hvcc_before_a_cra_keeps_the_previous_gop_available_to_rasl() {
        use codec_hevc::{
            hvcc::HevcDecoderConfigurationRecord, nalu::HevcNalUnit, params::HevcSps,
        };
        use tokio_util::bytes::Bytes;
        use wire_codec::nalu::find_annexb_nalu_ranges;
        use wire_codec::{WireDecode, WireEncode};

        // Two five-picture x265 GOPs with two slices per picture. Publish
        // the same sequence header before both the IDR and the CRA.
        let sample = Bytes::from_static(include_bytes!("../../decode/tests/open_gop.h265"));
        let units: Vec<_> = find_annexb_nalu_ranges(&sample)
            .map(|(_, range)| sample.slice(range))
            .collect();
        let sps =
            HevcSps::from_nalu(&HevcNalUnit::decode_exact(units[1].clone()).unwrap()).unwrap();
        let config = HevcDecoderConfigurationRecord::try_from_parameter_sets(
            vec![units[0].clone()],
            vec![units[1].clone()],
            vec![units[2].clone()],
            &sps,
        )
        .unwrap()
        .encode_to_bytes()
        .unwrap();
        let mut flv = b"FLV\x01\x01\0\0\0\x09\0\0\0\0".to_vec();
        let (gops, remainder) = units.as_chunks::<13>();
        assert!(remainder.is_empty());
        for (i, gop) in gops.iter().enumerate() {
            let time = (i * 100) as u8;
            push_video_tag(&mut flv, time, b"\x90hvc1", &config);
            for (j, pair) in gop[3..].as_chunks::<2>().0.iter().enumerate() {
                let mut body = Vec::new();
                for nalu in pair {
                    body.extend_from_slice(&(nalu.len() as u32).to_be_bytes());
                    body.extend_from_slice(nalu);
                }
                let header = if j == 0 { b"\x93hvc1" } else { b"\xa3hvc1" };
                push_video_tag(&mut flv, time + j as u8 * 20, header, &body);
            }
        }
        let session = crate::Inputs::from_bytes("open-gop.flv", flv.into(), None).unwrap();
        assert_eq!(session.picture_references(FrameId(7)).unwrap().poc, 8);
        let rasl = session.picture_references(FrameId(8)).unwrap();
        assert_eq!(rasl.poc, 6);
        assert!(!rasl.skipped_rasl());
        assert_eq!(rasl.missing_slot_count(), 0);
        assert!(rasl.slices[0].lists[0].iter().flatten().any(|id| id.0 < 6));
    }

    #[test]
    fn enhanced_flv_hevc_exposes_hvcc_sps_and_two_byte_coded_frames_x() {
        use std::num::NonZeroU32;

        use codec_hevc::{
            hvcc::{HevcDecoderConfigurationRecord, HevcNaluLengthSize},
            params::{HevcPps, HevcSps},
        };
        use wire_codec::WireEncode;

        let sps = HevcSps::minimal_main(
            NonZeroU32::new(640).unwrap(),
            NonZeroU32::new(360).unwrap(),
            Default::default(),
        );
        let mut hvcc = HevcDecoderConfigurationRecord::try_from_parameter_sets(
            vec![],
            vec![sps.to_nalu().encode_to_bytes().unwrap()],
            vec![HevcPps::default().to_nalu().encode_to_bytes().unwrap()],
            &sps,
        )
        .unwrap();
        hvcc.length_size = HevcNaluLengthSize::TwoBytes;
        let mut flv = b"FLV\x01\x01\0\0\0\x09\0\0\0\0".to_vec();
        push_video_tag(&mut flv, 0, b"\x90hvc1", &hvcc.encode_to_bytes().unwrap());
        push_video_tag(
            &mut flv,
            40,
            b"\x93hvc1",
            b"\0\x03\x46\x01\x50\0\x04\x26\x01\xaf\xbb",
        );
        let session = assert_video_packet_offsets(flv.clone(), crate::codecs::HEVC, &[2]);
        assert!(session.picture_references(FrameId(0)).is_none());
        let idr = session.picture_references(FrameId(1)).unwrap();
        assert_eq!(idr.poc, 0);
        assert_eq!(idr.slices[0].sub_unit_id, session.frames[1].sub_units[1]);
        let config = session.resolve_lineage(EntityAnchor::Packet(PacketId(0)));
        let view = inspect_lineage_node(&session, config.active_node().unwrap()).unwrap();
        let width = view
            .tree
            .find_by_path("sps_rbsp.pic_width_in_luma_samples")
            .unwrap();
        assert_eq!(width.value, SyntaxValue::UInt(640));
        let coded = session.resolve_lineage(EntityAnchor::Packet(PacketId(1)));
        let view = inspect_lineage_node(&session, coded.active_node().unwrap()).unwrap();
        assert_eq!(
            view.tree.find_by_path("slice_type").unwrap().value,
            SyntaxValue::UInt(2)
        );
        assert_eq!(
            view.tree.find_by_path("slice_qp_y").unwrap().value,
            SyntaxValue::Int(26)
        );
        assert_eq!(
            view.tree.find_by_path("pic_type").unwrap().value,
            SyntaxValue::UInt(2)
        );

        // A truncated PPS has enough bits to change num_extra_slice_header_bits.
        // It remains inspectable, but must not replace the last complete PPS.
        push_video_tag(&mut flv, 80, b"\x93hvc1", b"\0\x08\x44\x01\xc2");
        push_video_tag(&mut flv, 120, b"\x93hvc1", b"\0\x04\x26\x01\xaf\xbb");
        let session = crate::Inputs::from_bytes("short.flv", flv.into(), None).unwrap();
        assert!(session.frames[2].is_corrupted);
        let partial = session.sub_units_of(session.frames[2].id)[0];
        assert_eq!(partial.inspect_target, crate::targets::HEVC_NALU);
        assert_eq!(partial.byte_range.len(), 3);
        let stack = session.resolve_lineage(EntityAnchor::Packet(PacketId(3)));
        let next = inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
        assert_eq!(
            next.tree.find_by_path("slice_type").unwrap().value,
            SyntaxValue::UInt(2)
        );
    }

    #[test]
    fn test_demo_flv_ingestion_lineage_inspection_doctor_filter_and_export() {
        let raw = demo::build_demo_flv_bytes();
        let session = crate::Inputs::from_bytes("demo.flv", raw, None).unwrap();

        assert_eq!(session.format, crate::formats::FLV);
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
            .find(|f| f.kind == FrameKind::Config && f.codec == crate::codecs::AVC)
            .expect("avcC frame present");
        let lineage = session.resolve_lineage(EntityAnchor::Frame(avcc_frame.id));
        assert_eq!(lineage.slots.len(), 2);

        let tag_view =
            inspect_lineage_node(&session, lineage.slots[0].active_node().unwrap()).unwrap();
        assert_eq!(
            tag_view
                .tree
                .find_by_path("tag_header.tag_flags.tag_type")
                .unwrap()
                .value,
            SyntaxValue::UInt(9)
        );

        let avcc_view =
            inspect_lineage_node(&session, lineage.slots[1].active_node().unwrap()).unwrap();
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
            .find(|s| s.inspect_target == crate::targets::H264_SPS)
            .expect("SPS child sub-unit inside avcC");
        let sps_lineage = session.resolve_lineage(EntityAnchor::SubUnit(sps_sub.id));
        let sps_view = inspect_lineage_node(
            &session,
            sps_lineage.slots.last().unwrap().active_node().unwrap(),
        )
        .unwrap();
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
        let reingested = crate::Inputs::from_bytes("slice.flv", exported, None).unwrap();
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
        let session = crate::Inputs::from_bytes(
            "sample.h264",
            raw,
            Some(std::path::Path::new("sample.h264")),
        )
        .unwrap();
        assert_eq!(session.format, crate::formats::AVC_ANNEX_B);
        assert_eq!(session.frames.len(), 3);
        assert_eq!(session.summary.keyframe_count, 1);

        let sps_lineage = session.resolve_lineage(EntityAnchor::SubUnit(session.sub_units[0].id));
        let sps_view = inspect_lineage_node(
            &session,
            sps_lineage.slots.last().unwrap().active_node().unwrap(),
        )
        .unwrap();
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
            tools: Default::default(),
        };
        let obu_seq = Av1Obu::try_from(&seq_hdr).unwrap();
        let obu_frame = Av1Obu::new(Av1ObuType::Frame, Bytes::from_static(&[0x00, 0x11, 0x22]));
        let raw_obus = encode_av1_obus(&[obu_seq.clone(), obu_frame.clone()]);

        let obu_session = crate::Inputs::from_bytes("sample.obu", raw_obus.clone(), None).unwrap();
        assert_eq!(obu_session.format, crate::formats::AV1_OBU);
        assert_eq!(obu_session.frames.len(), 2);
        let seq_sub = obu_session
            .sub_units
            .iter()
            .find(|s| s.inspect_target == crate::targets::AV1_SEQUENCE_HEADER)
            .expect("Av1SequenceHeader sub-unit");
        let seq_view = inspect_lineage_node(
            &obu_session,
            obu_session
                .resolve_lineage(EntityAnchor::SubUnit(seq_sub.id))
                .slots
                .last()
                .unwrap()
                .active_node()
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

        let vp8_session = crate::Inputs::from_bytes("clip.ivf", ivf.freeze(), None).unwrap();
        assert_eq!(vp8_session.format, crate::formats::IVF);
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
            crate::Inputs::from_bytes("slice.ivf", sample, None)
                .unwrap()
                .frames
                .len(),
            1
        );
        let vp8_view = inspect_lineage_node(
            &vp8_session,
            vp8_session
                .resolve_lineage(EntityAnchor::Frame(vp8_session.frames[0].id))
                .slots
                .last()
                .unwrap()
                .active_node()
                .unwrap(),
        )
        .unwrap();
        assert!(vp8_view.error_message.is_none());
    }

    #[test]
    fn control_text_is_inspectable_without_copying_secrets_into_event_metadata() {
        use tokio_util::bytes::Bytes;

        let sdp = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=PRIVATE\r\nt=0 0\r\nm=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\n";
        let rtsp = "DESCRIBE rtsp://example.org/live?token=PRIVATE RTSP/1.0\r\nCSeq: 5\r\nAuthorization: Basic PRIVATE\r\n\r\n";
        for (format, text) in [(crate::formats::SDP, sdp), (crate::formats::RTSP, rtsp)] {
            let source = ByteSource::from_bytes("recording", Bytes::from_static(text.as_bytes()));
            let session = crate::Inputs::from_source(source, format).unwrap();
            assert_eq!(session.signaling.len(), 1);
            let event = &session.signaling[0];
            assert!(event.evidence == analyzer_core::SignalingEvidence::Metadata);
            assert_eq!(session.signaling_text(event.id), Some(text));
            assert!(!session.frames[0].is_corrupted);
            let json = serde_json::to_string(event).unwrap();
            assert!(!json.contains("PRIVATE") && !json.contains("transcript"));
            assert!(!format!("{session:?}").contains("PRIVATE"));
            assert!(!export_doctor_json(&session).unwrap().contains("PRIVATE"));
            assert!(!export_doctor_markdown(&session).contains("PRIVATE"));
        }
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
            crate::Inputs::from_bytes("audio.aac", Bytes::from(adts_buf), None).unwrap();
        assert_eq!(adts_session.format, crate::formats::ADTS);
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
            crate::Inputs::from_bytes("session.rtsp", Bytes::from(transcript), None).unwrap();
        assert_eq!(rtsp_session.format, crate::formats::RTSP);
        assert_eq!(rtsp_session.signaling.len(), 2);
        let res_sig = &rtsp_session.signaling[1];
        let sig_lineage = rtsp_session.resolve_lineage(EntityAnchor::Signaling(res_sig.id));
        assert_eq!(sig_lineage.slots.len(), 2);

        let rtsp_view =
            inspect_lineage_node(&rtsp_session, sig_lineage.slots[0].active_node().unwrap())
                .unwrap();
        assert!(rtsp_view.error_message.is_none());
        let sdp_view =
            inspect_lineage_node(&rtsp_session, sig_lineage.slots[1].active_node().unwrap())
                .unwrap();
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

        let session = crate::Inputs::from_bytes("capture.pcap", pcap.freeze(), None).unwrap();
        assert_eq!(session.format, crate::formats::PCAP);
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
        let stun_view = inspect_lineage_node(
            &session,
            session
                .resolve_lineage(EntityAnchor::Signaling(session.signaling[0].id))
                .slots
                .first()
                .unwrap()
                .active_node()
                .unwrap(),
        )
        .unwrap();
        assert!(stun_view.error_message.is_none());

        let rtp_pkt_lineage =
            session.resolve_lineage(EntityAnchor::Packet(key_frame.packet_ids[0]));
        let rtp_view =
            inspect_lineage_node(&session, rtp_pkt_lineage.slots[0].active_node().unwrap())
                .unwrap();
        assert!(rtp_view.error_message.is_none());
    }
}
