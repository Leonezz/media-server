use analyzer_app::{AppCommand, ByteDomain, SyntaxLayer, WorkspaceEngine};
use analyzer_core::{FrameKind, HttpDirection, InspectTarget};

use super::*;

fn chunked(bytes: &Bytes, split: Option<usize>, strip_transport: bool) -> AnalysisSession {
    let mut wire = b"HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
    let parts = match split {
        Some(at) => vec![&bytes[..at], &bytes[at..]],
        None => vec![&bytes[..]],
    };
    for data in parts {
        wire.extend_from_slice(format!("{:X};demo=1\r\n", data.len()).as_bytes());
        wire.extend_from_slice(data);
        wire.extend_from_slice(b"\r\n");
    }
    wire.extend_from_slice(b"0\r\nX-Test: done\r\n\r\n");
    let url = serve_http(Bytes::from(wire.clone())).replace(".flv?", ".m4s?");
    let capture = LiveCaptureHandle::start_with_options(
        url,
        CaptureOptions {
            strip_transport,
            ..Default::default()
        },
    )
    .unwrap();
    wait_for_eof(&capture);
    assert!(
        matches!(capture.status(), LiveStatus::Stopped { .. }),
        "{:?}",
        capture.status()
    );
    let session = capture.snapshot();
    assert_eq!(session.source.as_slice(), bytes.as_ref());
    if strip_transport {
        assert!(session.transport.is_empty());
        assert!(session.http_stream(HttpDirection::Rx).is_none());
    } else {
        assert_eq!(
            session.http_stream(HttpDirection::Rx).unwrap().as_slice(),
            wire
        );
        for pkt in &session.packets {
            let spans = session.http_media_spans(pkt.byte_range.clone());
            let mut offset = pkt.byte_range.start;
            for span in spans {
                assert_eq!(span.media.start, offset);
                let event = session.transport_event(span.record).unwrap();
                let http = event.http.as_ref().unwrap();
                let local = http.packet_overlap(pkt).unwrap();
                assert_eq!(&http.bytes[local.clone()], &bytes[span.media.clone()]);
                assert_eq!(
                    session.transport_packet_at(span.record, local.start),
                    Some(pkt)
                );
                assert_eq!(
                    session.transport_packet_at(span.record, local.end - 1),
                    Some(pkt)
                );
                assert_eq!(http.media_offset(http.data_range.end), None);
                assert_eq!(http.media_offset(0), None);
                offset = span.media.end;
            }
            assert_eq!(offset, pkt.byte_range.end);
        }
    }
    session
}

#[test]
fn split_and_complete_mdat_expand_in_place_and_preserve_the_selected_sample() {
    let raw = sample_fmp4();
    let local = AnalysisSession::from_bytes("local.m4s", raw.clone(), None).unwrap();
    let video = local
        .frames
        .iter()
        .find(|f| f.kind == FrameKind::VideoKey)
        .unwrap();
    let mdat = *video.packet_ids.last().unwrap();
    let audio = local
        .packet(mdat)
        .unwrap()
        .all_frame_ids()
        .filter_map(|id| local.frame(id))
        .find(|f| f.kind == FrameKind::Audio)
        .unwrap();
    let moov = local.mp4_record(video.id).unwrap().init;
    let stack = local.resolve_lineage(EntityAnchor::Packet(moov));
    let init = inspect_lineage_node(&local, stack.active_node().unwrap()).unwrap();
    assert!(
        init.tree
            .nodes
            .iter()
            .any(|n| n.name() == "audio_object_type")
    );
    assert!(
        init.tree
            .nodes
            .iter()
            .any(|n| n.name() == "avc_decoder_configuration_record")
    );
    let direct = local.resolve_lineage(EntityAnchor::Frame(video.id));
    let coded = inspect_lineage_node(&local, direct.active_node().unwrap()).unwrap();
    assert_eq!(coded.target, InspectTarget::Mp4Sample);
    let length = coded
        .tree
        .nodes
        .iter()
        .find(|n| n.name() == "nalu_length")
        .unwrap();
    let start = video.byte_range.start + length.span.byte_range().start;
    for split in [None, Some(start + 1)] {
        let stripped = chunked(&raw, split, true);
        let full = chunked(&raw, split, false);
        assert_eq!(stripped.frames, full.frames);
        assert_eq!(stripped.frames.len(), local.frames.len());
        let spans = full.http_media_spans(start..start + length.span.byte_range().len());
        assert_eq!(spans.len(), if split.is_some() { 2 } else { 1 });
        let record = spans[0].record;
        let (mut engine, _) = WorkspaceEngine::new(vec![("source".into(), None, full)]);
        engine.reduce(AppCommand::SelectAnchor(EntityAnchor::Transport(record)));
        let view = engine.active_tab().inspect_view.as_ref().unwrap();
        let packet = view
            .transport_packet_nodes()
            .find(|(_, pid)| *pid == mdat)
            .unwrap()
            .0;
        assert_eq!(view.transport_packet(packet), Some((mdat, split.is_none())));
        engine.reduce(AppCommand::ExpandSyntaxNode(packet));
        let sample_node = |engine: &WorkspaceEngine, frame| {
            let view = engine.active_tab().inspect_view.as_ref().unwrap();
            view.tree
                .nodes
                .iter()
                .find(|n| view.mp4_sample(n.id) == Some(frame))
                .unwrap()
                .id
        };
        let second_track = sample_node(&engine, audio.id);
        engine.reduce(AppCommand::SelectSyntaxNode(second_track));
        assert_eq!(engine.active_tab().inspected_frame(), Some(audio.id));
        assert_eq!(engine.active_tab().record_map().unwrap().frame, audio.id);
        let sample = sample_node(&engine, video.id);
        engine.reduce(AppCommand::ExpandSyntaxNode(sample));
        let tab = engine.active_tab();
        assert_eq!(tab.selection.anchor, EntityAnchor::Transport(record));
        assert_eq!(tab.inspected_frame(), Some(video.id));
        let view = tab.inspect_view.as_ref().unwrap();
        let nalu = view
            .tree
            .nodes
            .iter()
            .find(|n| n.name() == "nalu_length")
            .unwrap();
        assert_eq!(nalu.value, length.value);
        let id = nalu.id;
        let projection = tab.byte_projection(view);
        assert_eq!(projection.domain, ByteDomain::Received);
        let bytes = projection.display_ranges(nalu.span.byte_range());
        assert_eq!(
            bytes,
            spans.iter().map(|s| s.wire.clone()).collect::<Vec<_>>()
        );
        assert!(
            tab.syntax_rows()
                .iter()
                .any(|r| !r.enclosing && r.id == id && r.layer == SyntaxLayer::Codec)
        );
        engine.reduce(AppCommand::SelectSyntaxNode(id));
        engine.reduce(AppCommand::SelectAnchor(EntityAnchor::Packet(moov)));
        engine.reduce(AppCommand::NavigateBack);
        engine.reduce(AppCommand::SetStripTransport(true));
        let tab = engine.active_tab();
        assert_eq!(tab.selection.anchor, EntityAnchor::Packet(mdat));
        let view = tab.inspect_view.as_ref().unwrap();
        assert_eq!(view.target, InspectTarget::IsobmffBox);
        let field = view
            .tree
            .get(tab.selection.selected_node_id.unwrap())
            .unwrap();
        assert_eq!(field.name(), "nalu_length");
        assert_eq!(
            field.span.byte_range().start + local.packet(mdat).unwrap().byte_range.start,
            start
        );
        assert_eq!(tab.inspected_frame(), Some(video.id));
    }
}

#[test]
fn timing_cells_select_the_requested_track_and_never_invent_timestamp_bytes() {
    use analyzer_app::TimingField;
    let session = AnalysisSession::from_bytes("local.m4s", sample_fmp4(), None).unwrap();
    let mut engine = WorkspaceEngine::new(vec![("fixture".to_string(), None, session)]).0;
    for kind in [FrameKind::Audio, FrameKind::VideoKey] {
        let frame = engine
            .active_tab()
            .session
            .frames
            .iter()
            .find(|f| f.kind == kind)
            .unwrap()
            .id;
        for (field, name) in [
            (TimingField::Container, "box_type"),
            (TimingField::Decode, "decode_time_ns"),
            (TimingField::Presentation, "presentation_time_ns"),
            (
                TimingField::Codec,
                if kind == FrameKind::Audio {
                    "sample_data"
                } else {
                    "nalu_length"
                },
            ),
        ] {
            engine.reduce(AppCommand::SelectTimingField { frame, field });
            let tab = engine.active_tab();
            assert_eq!(tab.inspected_frame(), Some(frame));
            let view = tab.inspect_view.as_ref().unwrap();
            let node = view
                .tree
                .get(tab.selection.selected_node_id.unwrap())
                .unwrap();
            assert_eq!(node.name(), name);
            assert_eq!(tab.selected_timing_field(), Some(field));
            let record = tab.session.mp4_record(frame).unwrap();
            let time = match field {
                TimingField::Decode => Some(record.dts_ns),
                TimingField::Presentation => Some(record.pts_ns),
                _ => None,
            };
            if let Some(ns) = time {
                assert_eq!(node.value, wire_codec::SyntaxValue::UInt(ns));
                assert_eq!(node.span.effective_bits, 0);
            } else {
                assert_ne!(node.span.effective_bits, 0);
            }
        }
    }
}

#[test]
fn range_inside_an_ignored_200_response_never_maps_the_prefix_or_suffix() {
    let mut acc = accumulator::LiveSessionAccumulator::new("range", InputFormat::Mp4);
    let now = Instant::now();
    acc.begin_http_media(5..13);
    let wire = Bytes::from_static(b"extra\x00\x00\x00\x08freeend");
    acc.push_http_body(now, HttpBodyKind::Body, wire.slice(..7));
    acc.push_http_body(now, HttpBodyKind::Body, wire.slice(7..));
    acc.push_http_box(now, TapUnitId(42), *b"free", 8);
    let session = acc.snapshot();
    let rx = session.http_stream(HttpDirection::Rx).unwrap();
    assert_eq!(rx.as_slice(), wire.as_ref());
    assert_eq!(session.source.as_slice(), &wire[5..13]);
    for i in 0..wire.len() {
        let (record, offset) = session.http_record_at(HttpDirection::Rx, i).unwrap();
        let http = session
            .transport_event(record)
            .unwrap()
            .http
            .as_ref()
            .unwrap();
        assert_eq!(
            http.media_offset(offset),
            (5..13).contains(&i).then(|| i - 5)
        );
        assert_eq!(
            session.transport_packet_at(record, offset).is_some(),
            (5..13).contains(&i)
        );
    }
    let spans = session.http_media_spans(0..8);
    assert_eq!(spans[0].wire, 5..7);
    assert_eq!(spans[1].wire, 7..13);
}

#[test]
fn signed_manifest_is_available_locally_without_copying_it_into_reports_or_logs() {
    let raw = Bytes::from_static(b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nsegment.m4s?sig=signed-child-key\n#EXT-X-ENDLIST\n");
    let mut acc = accumulator::LiveSessionAccumulator::new("manifest", InputFormat::Mp4);
    acc.push_manifest(
        Instant::now(),
        client_utils::tap::ManifestKind::HlsPlaylist,
        raw.clone(),
    );
    let session = acc.snapshot();
    let event = &session.signaling[0];
    assert!(event.raw_text.is_none());
    assert_eq!(
        session.signaling_text(event.id).unwrap().as_bytes(),
        raw.as_ref()
    );
    for public in [
        export_doctor_json(&session).unwrap(),
        export_doctor_markdown(&session),
        format!("{session:?}"),
    ] {
        assert!(!public.contains("signed-child-key"));
    }
}
