use analyzer_app::{AppCommand, ByteDomain, RecordPartKind, SyntaxLayer, WorkspaceEngine};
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
            protocol: Some(LiveProtocol::HttpFmp4),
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
fn direct_fragment_url_explains_the_required_input_without_echoing_the_url() {
    let bytes = sample_fmp4();
    let full = AnalysisSession::from_bytes("clip.m4s", bytes.clone(), None).unwrap();
    for (box_type, hint) in [
        (*b"moof", crate::errors::MISSING_INIT),
        (*b"mdat", crate::errors::MISSING_FRAGMENT),
    ] {
        let first = full
            .packets
            .iter()
            .find(|p| full.mp4_box_type(p.id) == Some(box_type))
            .unwrap();
        let body = &bytes[first.byte_range.start..];
        let header = format!(
            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        let url = serve_http([header.as_bytes(), body].concat().into())
            .replace("/secret-stream.flv?", "/hls/live/segment.m4s?");
        let handle = LiveCaptureHandle::start_with_options(
            url,
            CaptureOptions {
                protocol: Some(LiveProtocol::HttpFmp4),
                ..Default::default()
            },
        )
        .unwrap();
        wait_for_eof(&handle);
        let LiveStatus::Failed(issue) = handle.status() else {
            panic!("expected a fragment error")
        };
        assert_eq!(issue.to_string(), hint);
        let error = handle.stop_and_wait(Duration::from_secs(1)).unwrap_err();
        assert_eq!(error.to_string(), hint);
        assert!(
            yams_diagnostics::find_source::<mp4_adapter::errors::Mp4AdapterError>(&error).is_some()
        );
        assert!(handle.snapshot().frames.is_empty());
    }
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
    let expected_lengths = coded
        .tree
        .nodes
        .iter()
        .filter(|n| n.name() == "nalu_length")
        .map(|n| {
            let span = n.span.byte_range();
            video.byte_range.start + span.start..video.byte_range.start + span.end
        })
        .collect::<Vec<_>>();
    let length_fields = |engine: &WorkspaceEngine| {
        engine
            .active_tab()
            .record_map()
            .unwrap()
            .lanes
            .into_iter()
            .filter(|lane| lane.layer == SyntaxLayer::Codec)
            .flat_map(|lane| lane.parts)
            .filter(|part| part.kind == RecordPartKind::NaluLength)
            .map(|part| part.range)
            .collect::<Vec<_>>()
    };
    for split in [None, Some(start + 1)] {
        let stripped = chunked(&raw, split, true);
        let full = chunked(&raw, split, false);
        assert_eq!(stripped.frames, full.frames);
        assert_eq!(stripped.frames.len(), local.frames.len());
        let spans = full.http_media_spans(start..start + length.span.byte_range().len());
        assert_eq!(spans.len(), if split.is_some() { 2 } else { 1 });
        let record = spans[0].record;
        let (mut engine, _) = WorkspaceEngine::new(vec![("source".into(), None, full)]);
        let open_mdat = |engine: &mut WorkspaceEngine| {
            engine.reduce(AppCommand::SelectAnchor(EntityAnchor::Transport(record)));
            let view = engine.active_tab().inspect_view.as_ref().unwrap();
            let packet = view
                .transport_packet_nodes()
                .find(|(_, pid)| *pid == mdat)
                .unwrap()
                .0;
            assert_eq!(view.transport_packet(packet), Some((mdat, split.is_none())));
            engine.reduce(AppCommand::ExpandSyntaxNode(packet));
        };
        open_mdat(&mut engine);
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
        engine.reduce(AppCommand::SelectSyntaxNode(sample));
        assert_eq!(length_fields(&engine), expected_lengths);
        engine.reduce(AppCommand::ExpandSyntaxNode(sample));
        assert_eq!(length_fields(&engine), expected_lengths);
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

        // Hiding HTTP at the sample itself restores a lazy mdat. Its field
        // map must still agree with the directly inspected sample.
        engine.reduce(AppCommand::SetStripTransport(false));
        open_mdat(&mut engine);
        let sample = sample_node(&engine, video.id);
        engine.reduce(AppCommand::ExpandSyntaxNode(sample));
        engine.reduce(AppCommand::SetStripTransport(true));
        assert_eq!(
            engine.active_tab().selection.anchor,
            EntityAnchor::Packet(mdat)
        );
        assert_eq!(engine.active_tab().inspected_frame(), Some(video.id));
        assert_eq!(length_fields(&engine), expected_lengths);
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

fn manifests(local: &AnalysisSession, size: usize) -> (usize, String, &'static str) {
    let boundary = local
        .packets
        .iter()
        .find(|p| local.mp4_box_type(p.id) == Some(*b"moof"))
        .unwrap()
        .byte_range
        .start;
    let hls = format!(
        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-PLAYLIST-TYPE:VOD\n\
         #EXT-X-MAP:URI=\"object\",BYTERANGE=\"{boundary}@0\"\n#EXTINF:2,\n\
         #EXT-X-BYTERANGE:{}@{boundary}\nobject\n#EXT-X-ENDLIST\n",
        size - boundary
    );
    let dash = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" profiles="urn:mpeg:dash:profile:isoff-live:2011" minBufferTime="PT1S" mediaPresentationDuration="PT2S">
        <Period id="0"><AdaptationSet id="0" contentType="video" mimeType="video/mp4">
        <SegmentTemplate timescale="1000" duration="2000" startNumber="1" initialization="init" media="$Number$"/>
        <Representation id="v0" bandwidth="1000000"/>
        </AdaptationSet></Period></MPD>"#;
    (boundary, hls, dash)
}

#[tokio::test]
async fn manifest_and_media_roles_survive_opaque_urls_and_ignored_ranges() {
    let bytes = sample_fmp4();
    let local = AnalysisSession::from_bytes("clip.m4s", bytes.clone(), None).unwrap();
    let (boundary, hls, dash) = manifests(&local, bytes.len());
    // This origin serves the entire file for both Range requests. The media
    // view must contain each box once even with both copies on the wire.
    for (path, manifest, target, init, media) in [
        (
            "/hls/live",
            hls.as_str(),
            InspectTarget::HlsPlaylist,
            ("/hls/object", &bytes[..]),
            ("/hls/object", &bytes[..]),
        ),
        (
            "/dash/live",
            dash,
            InspectTarget::DashMpd,
            ("/dash/init", &bytes[..boundary]),
            ("/dash/1", &bytes[boundary..]),
        ),
    ] {
        for strip_transport in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}{path}", listener.local_addr().unwrap());
            let protocol = match target {
                InspectTarget::HlsPlaylist => LiveProtocol::Hls,
                InspectTarget::DashMpd => LiveProtocol::Dash,
                _ => unreachable!(),
            };
            let capture = LiveCaptureHandle::start_with_options(
                url,
                CaptureOptions {
                    protocol: Some(protocol),
                    strip_transport,
                    ..Default::default()
                },
            )
            .unwrap();
            let responses = [(path, manifest.as_bytes()), init, media];
            tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(
                    client_utils::http::serve_get_responses(listener, &responses),
                    async {
                        while !capture.status().is_terminal() {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    }
                );
            })
            .await
            .unwrap_or_else(|_| panic!("{path} {:?}", capture.status()));
            assert!(
                matches!(capture.status(), LiveStatus::Stopped { .. }),
                "{:?}",
                capture.status()
            );
            let session = capture.snapshot();
            assert_eq!(session.signaling.len(), 1);
            let event = &session.signaling[0];
            assert_eq!(event.inspect_target, target);
            assert_eq!(session.signaling_text(event.id).unwrap(), manifest);
            let stack = session.resolve_lineage(EntityAnchor::Signaling(event.id));
            let view = inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
            assert!(view.error_message.is_none(), "{:?}", view.error_message);
            assert_eq!(session.transport.is_empty(), strip_transport);
            assert_eq!(session.packets.len(), local.packets.len());
            assert_eq!(session.frames.len(), local.frames.len());
            for (p, expected) in session.packets.iter().zip(local.packets.iter()) {
                assert_eq!(
                    session.source.slice_bytes(p.byte_range.clone()).unwrap(),
                    bytes.slice(expected.byte_range.clone())
                );
                let spans = session.http_media_spans(p.byte_range.clone());
                if strip_transport {
                    assert!(spans.is_empty());
                } else {
                    let rx = session.http_stream(HttpDirection::Rx).unwrap();
                    let mut pos = p.byte_range.start;
                    for span in spans {
                        assert_eq!(pos, span.media.start);
                        assert_eq!(
                            &rx.as_slice()[span.wire],
                            &session.source.as_slice()[span.media.clone()]
                        );
                        pos = span.media.end;
                    }
                    assert_eq!(pos, p.byte_range.end);
                }
            }
            for f in &session.frames {
                let rec = session.mp4_record(f.id).unwrap();
                let expected = local.mp4_record(f.id).unwrap();
                assert_eq!((rec.dts_ns, rec.pts_ns), (expected.dts_ns, expected.pts_ns));
                assert_eq!(rec.init, expected.init);
                if rec.clock().is_some() {
                    assert_eq!(expected.discontinuity_sequence, None);
                    assert_eq!(
                        rec.discontinuity_sequence,
                        (target == InspectTarget::HlsPlaylist).then_some(0)
                    );
                }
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
    assert!(event.transcript.is_none());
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

#[test]
fn fragment_duration_excludes_the_initial_composition_delay() {
    let mut frames = sample_frames();
    frames.retain(|item| item.frame.is_video());
    for item in &mut frames {
        let frame = &mut item.frame;
        if !frame.is_sequence_header() {
            frame.set_presentation_timestamp_ns(frame.get_decode_timestamp_ns() + 80_000_000);
        }
    }
    let bytes = mux_fmp4(frames);
    let file = AnalysisSession::from_bytes("delayed.m4s", bytes.clone(), None).unwrap();
    let stream = chunked(&bytes, None, true);
    let first = file
        .frames
        .iter()
        .find(|f| f.kind == FrameKind::VideoKey)
        .unwrap();
    let sample = file.mp4_record(first.id).unwrap();
    assert_eq!(sample.pts_ns - sample.dts_ns, 80_000_000);
    assert!(stream.summary.duration_ms > 0);
    assert_eq!(file.summary.duration_ms, stream.summary.duration_ms);
}

#[test]
fn hls_discontinuities_count_each_presentation_once_without_rewriting_clocks() {
    use std::fs;

    let bytes = sample_fmp4();
    let input = AnalysisSession::from_bytes("clip.m4s", bytes.clone(), None).unwrap();
    let (_, text, _) = manifests(&input, bytes.len());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("replay.m3u8");
    fs::write(dir.path().join("object"), &bytes).unwrap();
    fs::write(&path, &text).unwrap();
    let single = open_recording(&path).unwrap();
    assert!(single.summary.duration_ms > 0);
    assert_eq!(single.tracks.len(), 2);

    // Replay the very same byte ranges and timestamps after a discontinuity.
    // Both tracks share each clock, even if the playlist starts above zero.
    let (header, body) = text.split_at(text.find("#EXT-X-MAP").unwrap());
    let segment = body.strip_suffix("#EXT-X-ENDLIST\n").unwrap();
    fs::write(
        &path,
        format!("{header}#EXT-X-DISCONTINUITY-SEQUENCE:7\n{segment}#EXT-X-DISCONTINUITY\n{body}"),
    )
    .unwrap();
    let replay = open_recording(&path).unwrap();
    assert_eq!(replay.frames.len(), 2 * single.frames.len());
    assert_eq!(replay.tracks.len(), 2 * single.tracks.len());
    for (i, track) in replay.tracks.iter().enumerate() {
        let before = &single.tracks[i % single.tracks.len()];
        assert_eq!(track.source_track_id, before.source_track_id);
        let info = track.container_info.as_ref().unwrap();
        assert!(info.capabilities.indexed);
        assert_eq!(
            info.declared_sample_count.unwrap() as usize,
            single.track_frames(before.id).len() - single.track_configs(before.id).len()
        );
        if i >= single.tracks.len() {
            assert_ne!(
                track.init_packet,
                replay.tracks[i - single.tracks.len()].init_packet
            );
        }
        for id in replay.track_frames(track.id) {
            assert_eq!(
                track.init_packet,
                Some(replay.mp4_record(*id).unwrap().init)
            );
        }
    }
    assert_eq!(single.mp4_presentation_count(), 1);
    assert_eq!(replay.mp4_presentation_count(), 2);
    assert!(
        replay.diagnostics.is_empty(),
        "unexpected diagnostics across HLS discontinuity: {:?}",
        replay.diagnostics
    );
    let twice = 2 * single.summary.duration_ms;
    assert!(
        (twice..=twice + 1).contains(&replay.summary.duration_ms),
        "one presentation is {} ms, two are {} ms",
        single.summary.duration_ms,
        replay.summary.duration_ms
    );
    for (i, frame) in replay.frames.iter().enumerate() {
        let prior = &single.frames[i % single.frames.len()];
        let expected = single.mp4_record(prior.id).unwrap();
        let record = replay.mp4_record(frame.id).unwrap();
        assert_eq!(frame.kind, prior.kind);
        assert_eq!(record.clock(), expected.clock());
        assert_eq!(
            (record.dts_ns, record.pts_ns),
            (expected.dts_ns, expected.pts_ns)
        );
        if record.clock().is_some() {
            let sequence = 7 + (i / single.frames.len()) as u64;
            assert_eq!(record.discontinuity_sequence, Some(sequence));
            let chain = replay.resolve_lineage(EntityAnchor::Frame(frame.id));
            let sample = inspect_lineage_node(&replay, chain.active_node().unwrap()).unwrap();
            let field = sample.tree.find_by_path("discontinuity_sequence").unwrap();
            assert_eq!(field.value, wire_codec::SyntaxValue::UInt(sequence));
            assert_eq!(field.span.effective_bits, 0);
        }
    }
    let millis = replay.summary.duration_ms;
    let (engine, _) = WorkspaceEngine::new(vec![("replay".into(), None, replay)]);
    assert_eq!(
        engine.active_tab().overview().clock,
        analyzer_app::OverviewClock::MediaDuration {
            millis,
            presentations: 2
        }
    );
}

#[test]
fn local_playlists_keep_unselected_tracks_and_their_source_boxes() {
    use std::fs;

    let mut bytes = sample_fmp4().to_vec();
    // Make just the audio entry unknown, leaving its trun and all video samples intact.
    let entry = bytes
        .windows(4)
        .position(|fourcc| fourcc == b"mp4a")
        .unwrap();
    bytes[entry..entry + 4].copy_from_slice(b"zzzz");
    let bytes = Bytes::from(bytes);
    let file = AnalysisSession::from_bytes("movie.mp4", bytes.clone(), None).unwrap();
    let (boundary, hls, dash) = manifests(&file, bytes.len());
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("object"), &bytes).unwrap();
    fs::write(root.join("init"), &bytes[..boundary]).unwrap();
    fs::write(root.join("1"), &bytes[boundary..]).unwrap();
    for (name, manifest) in [("movie.m3u8", hls.as_str()), ("movie.mpd", dash)] {
        let path = root.join(name);
        fs::write(&path, manifest).unwrap();
        let session = open_recording(&path).unwrap();
        assert_eq!(session.tracks.len(), 2, "{name}");
        assert_eq!(session.frames.len(), file.frames.len());
        for (track, expected) in session.tracks.iter().zip(&file.tracks) {
            assert_eq!(track.id, expected.id);
            assert_eq!(track.source_track_id, expected.source_track_id);
            assert_eq!(track.init_packet, expected.init_packet);
            let info = track.container_info.as_ref().unwrap();
            let original = expected.container_info.as_ref().unwrap();
            assert_eq!(info.capabilities, original.capabilities);
            assert_eq!(info.declared_sample_count, original.declared_sample_count);
            assert!(info.declared_sample_count.unwrap() > 0);
            for (range, reference) in [
                (&info.trak_byte_range, &original.trak_byte_range),
                (&info.stsd_byte_range, &original.stsd_byte_range),
            ] {
                let range = range.clone().unwrap();
                let reference = reference.clone().unwrap();
                assert_eq!(range.start, manifest.len() + reference.start);
                assert_eq!(
                    session.source.slice_bytes(range).unwrap(),
                    bytes.slice(reference)
                );
            }
            if info.sample_entry_fourcc.as_deref() == Some("zzzz") {
                assert!(session.track_frames(track.id).is_empty());
                let stack = session.resolve_lineage(EntityAnchor::TrackConfig(track.id));
                let node = stack.active_node().unwrap();
                assert_eq!(node.badge, "STSD");
                assert!(
                    inspect_lineage_node(&session, node)
                        .unwrap()
                        .error_message
                        .is_none()
                );
            } else {
                assert!(info.capabilities.indexed);
            }
        }
    }
}

#[test]
fn recordings_keep_original_resource_offsets_sample_clocks_and_protect_all_files() {
    use std::fs;

    let bytes = sample_fmp4();
    let local = AnalysisSession::from_bytes("clip.m4s", bytes.clone(), None).unwrap();
    let (boundary, hls, dash) = manifests(&local, bytes.len());
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let object = root.join("媒体 file.mp4");
    let hls = hls.replace("object", "媒体%20file.mp4");
    let init = root.join("init");
    let part = root.join("1");
    fs::write(&object, &bytes).unwrap();
    fs::write(&init, &bytes[..boundary]).unwrap();
    fs::write(&part, &bytes[boundary..]).unwrap();
    for (name, text, head, body, offset, target) in [
        (
            "vod.M3U8",
            hls.as_str(),
            &object,
            &object,
            boundary as u64,
            InspectTarget::HlsPlaylist,
        ),
        ("vod.mpd", dash, &init, &part, 0, InspectTarget::DashMpd),
    ] {
        let manifest = root.join(name);
        fs::write(&manifest, text).unwrap();
        let session = open_recording(&manifest).unwrap();
        assert_eq!(session.origin, SessionOrigin::Recording);
        assert!(!session.has_packet_arrivals);
        assert!(session.transport.is_empty());
        assert!(session.packets.iter().all(|p| p.arrival_us == 0));
        let event = &session.signaling[0];
        assert_eq!(event.inspect_target, target);
        assert_eq!(session.signaling_text(event.id).unwrap(), text);
        assert_eq!(event.timestamp_us, 0);
        assert_eq!(event.direction, "FILE");
        assert_eq!(event.summary, format!("{name} ({}B)", text.len()));
        assert!(matches!(
            analyzer_app::project_stage_data(&session, EntityAnchor::Signaling(event.id)),
            analyzer_app::StageDataKind::Signaling {
                direction: analyzer_app::SignalingDirection::LocalFile,
                preview: Some((label, preview)),
                ..
            } if label == "Raw manifest" && preview == text
        ));
        assert_eq!(
            session.source.file_position(0),
            Some((manifest.as_path(), 0))
        );
        assert_eq!(
            session.source.file_position(text.len()),
            Some((head.as_path(), 0))
        );
        assert_eq!(
            session.source.file_position(text.len() + boundary),
            Some((body.as_path(), offset))
        );
        assert_eq!(session.source.as_slice()[text.len()..], bytes[..]);
        assert_eq!(session.frames.len(), local.frames.len());
        for (f, original) in session.frames.iter().zip(local.frames.iter()) {
            assert_eq!(f.kind, original.kind);
            assert_eq!(session.frame_time(f.id), local.frame_time(original.id));
            let origin = session.source.file_position(f.byte_range.start).unwrap();
            let distance = original.byte_range.start;
            let expected = if distance >= boundary {
                (body.as_path(), offset + (distance - boundary) as u64)
            } else {
                (head.as_path(), distance as u64)
            };
            assert_eq!(origin, expected);
        }
        let range = ExportRange {
            start_frame: 0,
            end_frame: session.frames.len() - 1,
            snap_to_gop_idr: false,
        };
        let alias = root.join(format!("{name}.alias"));
        fs::hard_link(body, &alias).unwrap();
        for destination in [&manifest, head, body, &alias] {
            let err =
                analyzer_core::export::write_sample(&session, range, destination, &[]).unwrap_err();
            assert!(err.to_string().contains("open recording"), "{err}");
        }
        let exported = root.join("out.mp4");
        analyzer_core::export::write_sample(&session, range, &exported, &[]).unwrap();
        assert_eq!(
            open_recording(&exported).unwrap().frames.len(),
            local.frames.len()
        );
    }
}

#[test]
fn master_and_nested_rendition_keep_distinct_local_labels() {
    use std::fs;

    let bytes = sample_fmp4();
    let local = AnalysisSession::from_bytes("clip.m4s", bytes.clone(), None).unwrap();
    let (_, hls, _) = manifests(&local, bytes.len());
    let dir = tempfile::tempdir().unwrap();
    let nested = dir.path().join("video");
    fs::create_dir(&nested).unwrap();
    fs::write(nested.join("object"), &bytes).unwrap();
    fs::write(nested.join("index.m3u8"), &hls).unwrap();
    let master = dir.path().join("index.m3u8");
    fs::write(
        &master,
        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=500000\nvideo/index.m3u8\n",
    )
    .unwrap();
    let session = open_recording(&master).unwrap();
    assert_eq!(session.signaling.len(), 2);
    let (file, offset) = session
        .source
        .relative_file_position(session.packets[0].byte_range.start)
        .unwrap();
    assert_eq!(file, std::path::Path::new("video").join("object"));
    assert_eq!(offset, 0);
    assert!(session.signaling[0].summary.starts_with("index.m3u8 "));
    assert!(session.signaling[1].summary.starts_with(&format!(
        "{} ",
        std::path::Path::new("video").join("index.m3u8").display()
    )));
    assert_eq!(
        session.signaling_text(session.signaling[1].id).unwrap(),
        hls
    );
    assert_eq!(session.frames.len(), local.frames.len());
}

#[test]
fn local_manifests_reject_external_resources_missing_files_and_live_or_cyclic_playlists() {
    use std::fs;
    let bytes = sample_fmp4();
    let local = AnalysisSession::from_bytes("clip.m4s", bytes.clone(), None).unwrap();
    let (_, hls, dash) = manifests(&local, bytes.len());
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("recording");
    fs::create_dir(&root).unwrap();
    fs::write(dir.path().join("object"), &bytes).unwrap();
    fs::write(root.join("short"), &bytes[..4]).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("../object", root.join("link")).unwrap();
    let missing = root.join("missing.m3u8");
    fs::write(
        &missing,
        hls.replace("object", "PRIVATE_FILENAME?token=private-token"),
    )
    .unwrap();
    let error = open_recording(&missing).unwrap_err();
    assert!(matches!(error, analyzer_core::AnalyzerError::LocalHls(_)));
    assert!(yams_diagnostics::find_source::<hls_client::errors::HlsClientError>(&error).is_some());
    let io = yams_diagnostics::find_source::<std::io::Error>(&error).unwrap();
    assert_eq!(io.kind(), std::io::ErrorKind::NotFound);
    assert!(io.raw_os_error().is_some());
    let message = format!("{error:?} {}", error.public_message());
    for field in [
        "io.not_found",
        "recording.read",
        "kind=segment",
        "request=2",
        "opened=1",
    ] {
        assert!(message.contains(field), "{message}");
    }
    for secret in ["PRIVATE_FILENAME", "private-token"] {
        assert!(!message.contains(secret), "{message}");
    }
    let rejected = |name: &str, text: &str, expected: &str| {
        let manifest = root.join(name);
        fs::write(&manifest, text).unwrap();
        let err = open_recording(&manifest).unwrap_err().public_message();
        assert!(err.contains(expected), "{name}: {err}");
        assert!(!err.contains("private-token"));
        if expected == "byte range" {
            for field in ["recording.range", "offset=0", "file_bytes=4", "length="] {
                assert!(err.contains(field), "{err}");
            }
        }
    };
    for (url, reason) in [
        ("object", "cannot open a referenced resource"),
        ("short", "byte range"),
        ("../object", "outside"),
        ("%2e%2e/object", "outside"),
        (
            "https://example.invalid/clip?key=private-token",
            "local files",
        ),
        #[cfg(unix)]
        ("link", "outside"),
    ] {
        rejected("vod.m3u8", &hls.replace("object", url), reason);
    }
    rejected(
        "vod.m3u8",
        &hls.replace("#EXT-X-ENDLIST", ""),
        "EXT-X-ENDLIST",
    );
    rejected(
        "vod.m3u8",
        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=128000\nvod.m3u8\n",
        "cyclic",
    );
    rejected("vod.mpd", &dash.replace("static", "dynamic"), "dynamic MPD");
    rejected(
        "vod.mpd",
        &dash.replace("initialization=\"init\"", "initialization=\"../object\""),
        "outside",
    );
}

#[test]
fn file_worker_can_cancel_between_a_manifest_and_its_children() {
    use analyzer_core::{AnalyzerError, AnalyzerResult, IndexObserver, IndexPhase};

    struct Cancel;
    impl IndexObserver for Cancel {
        fn checkpoint(&mut self, phase: IndexPhase) -> AnalyzerResult<()> {
            match phase {
                IndexPhase::Resources { .. } => Err(AnalyzerError::Cancelled),
                _ => Ok(()),
            }
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("recording.m3u8");
    std::fs::write(
        &path,
        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=128000\nmissing.m3u8\n",
    )
    .unwrap();
    assert!(matches!(
        open_recording_observed(&path, &mut Cancel),
        Err(AnalyzerError::Cancelled)
    ));
}
