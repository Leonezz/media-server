use super::*;
use analyzer_app::SessionId;
use analyzer_inputs::{TrackKind, demo};

fn demo_tab() -> SessionState {
    let session =
        analyzer_inputs::Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None)
            .unwrap();
    SessionState::new(SessionId(1), "demo".into(), None, false, session).0
}

#[test]
fn only_explicit_markers_appear_on_the_original_frame_numbers() {
    let mut tab = demo_tab();
    tab.set_frame_range((5, 9));
    assert_eq!(frame_marker(&tab, 5).as_deref(), Some("Start"));
    assert_eq!(frame_marker(&tab, tab.session.frames.len() - 1), None);
    tab.set_frame_range((5, 5));
    assert_eq!(frame_marker(&tab, 5).as_deref(), Some("Range"));
    tab.set_frame_range((5, 9));
    assert_eq!(frame_marker(&tab, 9).as_deref(), Some("End"));
    assert_eq!(frame_marker(&tab, 6), None);
    tab.clear_range();
    assert_eq!(frame_marker(&tab, 5), None);
    assert_eq!(frame_marker(&tab, 9), None);
}

#[test]
fn frame_descriptions_explain_unknown_slices_and_only_report_source_clocks() {
    let tab = demo_tab();
    let damaged = tab.session.frames.iter().find(|f| f.is_corrupted).unwrap();
    let describe = |session: &AnalysisSession, frame: &MediaFrame| {
        let timing = analyzer_app::TimingPoint::new(session, frame.id).unwrap();
        frames::frame_description(
            frame,
            analyzer_app::frame_badge(session, frame),
            &timing,
            session.frame_byte_len(frame.id),
        )
    };
    let text = describe(&tab.session, damaged);
    assert!(text.contains("Unknown slice type") && text.contains("Damaged frame"));
    assert!(
        text.contains("DTS 90 ms · PTS 90 ms") && text.contains("24 B"),
        "{text}"
    );
    let sample = include_bytes!("../../../../decode/tests/translation.h265");
    let raw =
        analyzer_inputs::Inputs::from_bytes("translation.h265", sample.as_slice().into(), None)
            .unwrap();
    let text = describe(&raw, raw.frames.last().unwrap());
    assert!(
        text.contains("No media timestamp") && text.contains("POC 2"),
        "{text}"
    );
    assert!(!text.contains("DTS") && !text.contains("PTS"));
}

#[test]
fn list_columns_follow_available_width() {
    assert_eq!(ListColumns::for_width(190.), ListColumns::Narrow);
    assert_eq!(ListColumns::for_width(254.), ListColumns::Standard);
    assert_eq!(ListColumns::for_width(304.), ListColumns::Wide);
    let mut tab = demo_tab();
    assert_eq!(RecordClock::for_tab(&tab), RecordClock::Pts);
    tab.analysis_view = analyzer_app::AnalysisView::Timing;
    assert_eq!(RecordClock::for_tab(&tab), RecordClock::Dts);
}

fn expanded_frame_rows(tab: &SessionState, frame: &MediaFrame) -> Vec<ListDisplayRow> {
    let rows = build_children(tab, EntityAnchor::Frame(frame.id));
    assert_eq!(FrameChildren::new(&tab.session, frame).len(), rows.len());
    rows
}

#[test]
fn frame_disclosure_counts_each_rtp_fragment_once() {
    // Classic PCAP, LINKTYPE_RAW. Two FU-A fragments share a timestamp.
    let mut pcap = vec![
        0xd4, 0xc3, 0xb2, 0xa1, 2, 0, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 255, 255, 0, 0, 101, 0, 0, 0,
    ];
    for (seq, pt, fu) in [(10, 0x60, 0x85), (11, 0xe0, 0x45)] {
        pcap.extend_from_slice(&[
            1, 0, 0, 0, seq, 0, 0, 0, 44, 0, 0, 0, 44, 0, 0, 0, 0x45, 0, 0, 44, 0, 1, 0, 0, 64, 17,
            0, 0, 127, 0, 0, 1, 127, 0, 0, 1, 0x13, 0x88, 0x13, 0x8a, 0, 24, 0, 0, 0x80, pt, 0,
            seq, 0, 1, 0x5f, 0x90, 1, 2, 3, 4, 0x7c, fu, 0x88, 0x84,
        ]);
    }
    let session = analyzer_inputs::Inputs::from_bytes("fragments.pcap", pcap.into(), None).unwrap();
    let (tab, _) = SessionState::new(SessionId(1), "rtp".into(), None, false, session);
    let frame = &tab.session.frames[0];
    assert_eq!(frame.sub_units.len(), 2);
    let rows = expanded_frame_rows(&tab, frame);
    assert!(matches!(
        rows.as_slice(),
        [
            ListDisplayRow::Linked {
                target: RecordLink::Packet(PacketId(0)),
                is_last: false,
                ..
            },
            ListDisplayRow::Linked {
                target: RecordLink::Packet(PacketId(1)),
                is_last: true,
                ..
            },
        ]
    ));
}

#[test]
fn annex_b_packet_disclosure_only_shows_its_own_nal() {
    // A bare start code followed by an AUD and IDR in one access unit.
    assert_paired_disclosure("paired.h264", &[9, 0x10], &[0x65, 0x88, 0x84, 0x21]);
    assert_paired_disclosure("paired.h265", &[0x46, 1, 0x10], &[0x28, 1, 0xac, 0x72]);
}

fn assert_paired_disclosure(name: &str, aud: &[u8], idr: &[u8]) {
    let prefix = &[0, 0, 1][..];
    let session = analyzer_inputs::Inputs::from_bytes(
        name,
        [prefix, prefix, aud, prefix, idr].concat().into(),
        Some(std::path::Path::new(name)),
    )
    .unwrap();
    let (tab, _) = SessionState::new(SessionId(1), "paired".into(), None, false, session);
    let frame = &tab.session.frames[0];
    assert_eq!(frame.packet_ids, [PacketId(1), PacketId(2)]);
    for (packet, unit) in [(PacketId(1), SubUnitId(0)), (PacketId(2), SubUnitId(1))] {
        let rows = build_children(&tab, EntityAnchor::Packet(packet));
        assert_eq!(
            rows.len(),
            1 + packet_unit_ids(tab.session.format, frame, packet).len()
        );
        assert!(matches!(rows.as_slice(), [
            ListDisplayRow::Linked { target: RecordLink::Frame(FrameId(0)), is_last: false, .. },
            ListDisplayRow::Linked { target: RecordLink::Unit(sub_unit_id), is_last: true, .. },
        ] if *sub_unit_id == unit));
    }
}

#[test]
fn single_packet_is_exposed_for_live_transport_only() {
    let mut tab = demo_tab();
    for frame in &tab.session.frames {
        let rows = expanded_frame_rows(&tab, frame);
        assert_eq!(rows.len(), frame.sub_units.len());
    }
    let session = std::sync::Arc::make_mut(&mut tab.session);
    session.origin = SessionOrigin::LiveTransport;
    let frame = &mut session.frames[0];
    assert_eq!(frame.packet_ids.len(), 1);
    frame.sub_units.clear();
    let rows = expanded_frame_rows(&tab, &tab.session.frames[0]);
    assert!(matches!(
        rows.as_slice(),
        [ListDisplayRow::Linked {
            target: RecordLink::Packet(_),
            is_last: true,
            ..
        }]
    ));
}

#[test]
fn frame_rows_resolve_visible_indices_around_expanded_children() {
    let mut tab = demo_tab();
    tab.list_tab = ListViewTab::MediaFrames;
    let parent = tab
        .session
        .frames
        .iter()
        .find(|f| !f.sub_units.is_empty())
        .unwrap()
        .id;
    tab.expanded_frame = Some(parent);
    let mut cache = None;
    let rows = ListRows::cached(&mut cache, &tab);
    assert!(!rows.children.is_empty());
    assert_eq!(
        rows.len(),
        tab.filter.visible_frame_ids.len() + rows.children.len()
    );
    assert!(rows.item(&tab, rows.len()).is_none());
    for &(frame_id, matched) in &tab.filter.visible_frame_ids {
        let row = rows
            .reveal(&tab, ScrollTarget::TimelineFrame(frame_id))
            .unwrap();
        assert!(
            matches!(rows.item(&tab, row), Some(ListDisplayRow::Frame { frame_id: id, matched: m }) if id == frame_id && m == matched)
        );
    }
    let track = tab.session.frame(parent).unwrap().track_id;
    tab.toggle_track_filter(track);
    let filtered = ListRows::cached(&mut cache, &tab);
    assert!(filtered.children.is_empty());
    assert!(
        filtered
            .reveal(&tab, ScrollTarget::TimelineFrame(parent))
            .is_none()
    );
    assert_eq!(filtered.len(), tab.filter.visible_frame_ids.len());
}

#[test]
fn packet_rows_keep_the_header_and_only_index_filtered_gaps() {
    let mut tab = demo_tab();
    tab.list_tab = ListViewTab::Packets;
    let mut cache = None;
    let all = ListRows::cached(&mut cache, &tab);
    assert!(matches!(
        all.item(&tab, 0),
        Some(ListDisplayRow::ContainerHeader)
    ));
    assert_eq!(all.packets.prefix, tab.session.packets.len());
    assert_eq!(all.len(), all.packets.len() + 1);
    assert!(all.packets.ids.is_empty());
    let audio = tab
        .session
        .tracks
        .iter()
        .find(|track| track.kind == TrackKind::Audio)
        .unwrap()
        .id;
    tab.toggle_track_filter(audio);
    tab.expanded_packet = tab
        .session
        .packets
        .iter()
        .find(|pkt| pkt.all_frame_ids().any(|id| tab.frame_visible(id)))
        .map(|pkt| pkt.id);
    let rows = ListRows::cached(&mut cache, &tab);
    assert!(!rows.children.is_empty());
    assert!(rows.packets.len() < all.packets.len());
    for packet in &tab.session.packets {
        let expected =
            packet.frame_id.is_none() || packet.all_frame_ids().any(|id| tab.frame_visible(id));
        let position = rows.reveal(&tab, ScrollTarget::TimelinePacket(packet.id));
        assert_eq!(position.is_some(), expected);
        if let Some(pos) = position {
            assert!(
                matches!(rows.item(&tab, pos), Some(ListDisplayRow::Packet { packet_id }) if packet_id == packet.id)
            );
        }
    }
    assert!(rows.item(&tab, rows.len()).is_none());
}

#[test]
fn transport_disclosure_resolves_partial_packet_rows_and_preserves_the_chunk_on_back() {
    use analyzer_app::WorkspaceEngine;
    use analyzer_inputs::{HttpPartKind, TransportEvent, WireRecord};

    let mut session =
        analyzer_inputs::Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None)
            .unwrap();
    session.origin = SessionOrigin::Reconstructed;
    let first = &session.packets[0];
    let last = &session.packets[1];
    let media = first.byte_range.end - 3..last.byte_range.start + 2;
    let mut bytes = format!("{:X}\r\n", media.len()).into_bytes();
    let start = bytes.len();
    bytes.extend_from_slice(&session.source.as_slice()[media.clone()]);
    let end = bytes.len();
    bytes.extend_from_slice(b"\r\n");
    let id = TransportId(0);
    session.transport.push(TransportEvent {
        id,
        index: 0,
        timestamp_us: 0,
        direction: "Rx".into(),
        protocol: "HTTP".into(),
        summary: "Chunk #1".into(),
        byte_range: 0..0,
        inspect_target: HttpPartKind::Chunk.wire().target,
        wire: Some(WireRecord {
            kind: HttpPartKind::Chunk.wire(),
            chunk_number: Some(1),
            bytes: bytes.into(),
            data_range: start..end,
            media: Some(analyzer_core::WireMediaMapping {
                wire_start: end - media.len(),
                source: media,
            }),
        }),
    });
    let (mut engine, _) = WorkspaceEngine::new(vec![("demo".into(), None, session)]);
    engine.reduce(AppCommand::SelectAnchor(EntityAnchor::Transport(id)));
    engine.reduce(AppCommand::RevealTransportPackets(id));
    let tab = engine.active_tab();
    assert_eq!(tab.list_tab, ListViewTab::Transport);
    let view = tab.inspect_view.as_ref().unwrap();
    assert_eq!(
        view.tree
            .get(tab.selection.selected_node_id.unwrap())
            .unwrap()
            .name(),
        "chunk_data"
    );
    let rows = ListRows::cached(&mut None, tab);
    assert_eq!(rows.len(), 3);
    assert_eq!(rows.cursor(tab), Some(0));
    assert!(matches!(
        rows.branch(tab, true),
        Some(AppCommand::SelectAnchor(EntityAnchor::Packet(PacketId(0))))
    ));
    assert!(matches!(
        rows.branch(tab, false),
        Some(AppCommand::ToggleExpandedTransport(TransportId(0)))
    ));
    assert!(
        matches!(rows.item(tab,0), Some(ListDisplayRow::Transport{ transport_id }) if transport_id == id)
    );
    assert!(matches!(
        rows.item(tab, 1),
        Some(ListDisplayRow::Linked {
            target: RecordLink::Packet(PacketId(0)),
            byte_len: 3,
            is_last: false,
            ..
        })
    ));
    assert!(matches!(
        rows.item(tab, 2),
        Some(ListDisplayRow::Linked {
            target: RecordLink::Packet(PacketId(1)),
            byte_len: 2,
            is_last: true,
            ..
        })
    ));
    engine.reduce(AppCommand::SelectAnchor(EntityAnchor::Packet(PacketId(1))));
    assert_eq!(
        engine.active_tab().inspect_view.as_ref().unwrap().target,
        analyzer_inputs::targets::FLV_TAG
    );
    engine.reduce(AppCommand::NavigateBack);
    assert_eq!(
        engine.active_tab().selection.anchor,
        EntityAnchor::Transport(id)
    );
    assert_eq!(engine.active_tab().expanded_transport, Some(id));
    let tab = engine.active_tab();
    let fragment = tab.selection.selected_node_id.unwrap();
    assert!(tab.visible_syntax_nodes().contains(&fragment));
    assert_eq!(
        tab.inspect_view
            .as_ref()
            .unwrap()
            .transport_packet(fragment),
        Some((PacketId(1), false))
    );

    // The last byte belongs to the second packet, even though only its
    // first two bytes are present in this chunk.
    engine.reduce(AppCommand::SelectByteOffset(end - 1));
    let tab = engine.active_tab();
    assert_eq!(rows.cursor(tab), Some(2));
    assert!(rows.step(tab, true).is_none());
    assert!(matches!(
        rows.step(tab, false),
        Some(AppCommand::SelectAnchor(EntityAnchor::Packet(PacketId(0))))
    ));
    assert!(matches!(
        rows.branch(tab, false),
        Some(AppCommand::SelectAnchor(EntityAnchor::Transport(
            TransportId(0)
        )))
    ));
    assert!(matches!(
        rows.item(tab, rows.cursor(tab).unwrap()),
        Some(ListDisplayRow::Linked {
            target: RecordLink::Packet(PacketId(1)),
            ..
        })
    ));
    let view = tab.inspect_view.as_ref().unwrap();
    assert_eq!(
        view.transport_packet(tab.selection.selected_node_id.unwrap()),
        Some((PacketId(1), false))
    );
    engine.reduce(AppCommand::SetStripTransport(true));
    engine.reduce(AppCommand::SetListTab(ListViewTab::Transport));
    engine.reduce(AppCommand::RevealTransportPackets(id));
    let tab = engine.active_tab();
    assert_eq!(tab.list_tab, ListViewTab::Packets);
    assert_eq!(tab.selection.anchor, EntityAnchor::Packet(PacketId(1)));
    assert_eq!(tab.selection.selected_byte_offset, Some(1));
    assert_eq!(
        tab.inspect_view.as_ref().unwrap().target,
        analyzer_inputs::targets::FLV_TAG
    );
    assert_eq!(tab.session.transport.len(), 1);

    engine.reduce(AppCommand::SetStripTransport(false));
    engine.reduce(AppCommand::RevealTransportPackets(id));
    let tab = engine.active_tab();
    assert_eq!(tab.list_tab, ListViewTab::Transport);
    assert_eq!(tab.selection.anchor, EntityAnchor::Transport(id));
    assert_eq!(
        tab.selection.selected_node_id,
        tab.inspect_view.as_ref().unwrap().transport_payload()
    );
}

#[test]
fn signaling_rows_insert_only_the_selected_transcript_details() {
    let raw = b"DESCRIBE rtsp://localhost/test RTSP/1.0\r\nCSeq: 1\r\n\r\nRTSP/1.0 200 OK\r\nCSeq: 1\r\n\r\n";
    let session =
        analyzer_inputs::Inputs::from_bytes("test.rtsp", raw.to_vec().into(), None).unwrap();
    let (mut tab, _) = SessionState::new(SessionId(1), "rtsp".into(), None, false, session);
    tab.list_tab = ListViewTab::Signaling;
    tab.select_anchor(EntityAnchor::Signaling(SignalingId(0)), false);
    assert!(matches!(
        ListRows::cached(&mut None, &tab).branch(&tab, true),
        Some(AppCommand::ToggleExpandedSignaling(SignalingId(0)))
    ));
    tab.expanded_signaling = Some(SignalingId(0));
    let rows = ListRows::cached(&mut None, &tab);
    assert!(!rows.children.is_empty());
    assert!(matches!(
        rows.item(&tab, 1),
        Some(ListDisplayRow::DetailChild { .. })
    ));
    assert!(matches!(
        rows.item(&tab, rows.len() - 1),
        Some(ListDisplayRow::Signaling {
            signaling_id: SignalingId(1)
        })
    ));

    // RTSP includes the actual protocol frame after the transcript lines.
    let frame = tab.session.signaling[0].frame_id.unwrap();
    assert!(
        matches!(rows.branch(&tab, true), Some(AppCommand::SelectAnchor(EntityAnchor::Frame(f))) if f == frame)
    );
    assert!(
        matches!(rows.step(&tab, true), Some(AppCommand::SelectAnchor(EntityAnchor::Frame(f))) if f == frame)
    );
    tab.select_anchor(EntityAnchor::Frame(frame), false);
    assert_eq!(rows.cursor(&tab), Some(rows.len() - 2));
    assert!(matches!(
        rows.step(&tab, false),
        Some(AppCommand::SelectAnchor(EntityAnchor::Signaling(
            SignalingId(0)
        )))
    ));
    assert!(matches!(
        rows.step(&tab, true),
        Some(AppCommand::SelectAnchor(EntityAnchor::Signaling(
            SignalingId(1)
        )))
    ));
    tab.select_anchor(EntityAnchor::Signaling(SignalingId(1)), false);
    assert_eq!(rows.cursor(&tab), Some(rows.len() - 1));
    assert!(
        matches!(rows.step(&tab, false), Some(AppCommand::SelectAnchor(EntityAnchor::Frame(f))) if f == frame)
    );
    assert!(rows.step(&tab, true).is_none());

    // With only a transcript, Right must not jump to the next top-level record.
    std::sync::Arc::make_mut(&mut tab.session).signaling[0].frame_id = None;
    tab.select_anchor(EntityAnchor::Signaling(SignalingId(0)), false);
    let rows = ListRows::cached(&mut None, &tab);
    assert!(rows.branch(&tab, true).is_none());
    assert!(matches!(
        rows.step(&tab, true),
        Some(AppCommand::SelectAnchor(EntityAnchor::Signaling(
            SignalingId(1)
        )))
    ));
}

#[test]
fn keyboard_selection_follows_visible_packets_including_the_header() {
    let mut tab = demo_tab();
    tab.list_tab = ListViewTab::Packets;
    let audio = tab
        .session
        .tracks
        .iter()
        .find(|t| t.kind == TrackKind::Audio)
        .unwrap()
        .id;
    tab.toggle_track_filter(audio);
    tab.select_anchor(EntityAnchor::ContainerHeader, false);
    let rows = ListRows::cached(&mut None, &tab);
    assert_eq!(rows.cursor(&tab), Some(0));
    assert!(rows.step(&tab, false).is_none());
    assert!(rows.branch(&tab, true).is_none());
    let expected: Vec<_> = tab
        .session
        .packets
        .iter()
        .filter(|p| p.frame_id.is_none() || p.all_frame_ids().any(|id| tab.frame_visible(id)))
        .map(|p| p.id)
        .collect();
    assert!(expected.len() < tab.session.packets.len());
    for (i, id) in expected.into_iter().enumerate() {
        let Some(AppCommand::SelectAnchor(anchor)) = rows.step(&tab, true) else {
            panic!()
        };
        assert_eq!(anchor, EntityAnchor::Packet(id));
        tab.select_anchor(anchor, true);
        assert_eq!(rows.cursor(&tab), Some(i + 1));
        if i == 0 {
            assert!(matches!(
                rows.step(&tab, false),
                Some(AppCommand::SelectAnchor(EntityAnchor::ContainerHeader))
            ));
        }
    }
    assert!(rows.step(&tab, true).is_none());
}

#[test]
fn keyboard_can_enter_and_leave_subunits_and_packet_frames() {
    let mut tab = demo_tab();
    let frame = tab
        .session
        .frames
        .iter()
        .find(|f| !f.sub_units.is_empty() && !f.packet_ids.is_empty())
        .unwrap();
    let id = frame.id;
    let packet = frame.packet_ids[0];
    let unit = frame.sub_units[0];
    let mut cache = None;
    tab.list_tab = ListViewTab::MediaFrames;
    tab.select_anchor(EntityAnchor::Frame(id), false);
    let collapsed = ListRows::cached(&mut cache, &tab);
    assert!(collapsed.branch(&tab, false).is_none());
    assert!(
        matches!(collapsed.branch(&tab, true), Some(AppCommand::ToggleExpandedFrame(f)) if f == id)
    );
    tab.expanded_frame = Some(id);
    let rows = ListRows::cached(&mut cache, &tab);
    assert!(
        matches!(rows.branch(&tab, true), Some(AppCommand::SelectAnchor(EntityAnchor::SubUnit(s))) if s == unit)
    );
    tab.select_anchor(EntityAnchor::SubUnit(unit), true);
    assert_eq!(rows.cursor(&tab), Some(rows.children_at));
    assert!(
        matches!(rows.branch(&tab, false), Some(AppCommand::SelectAnchor(EntityAnchor::Frame(f))) if f == id)
    );
    tab.list_tab = ListViewTab::Packets;
    tab.select_anchor(EntityAnchor::Packet(packet), false);
    assert!(
        matches!(ListRows::cached(&mut cache, &tab).branch(&tab, true), Some(AppCommand::ToggleExpandedPacket(p)) if p == packet)
    );
    tab.expanded_packet = Some(packet);
    let rows = ListRows::cached(&mut cache, &tab);
    assert!(
        matches!(rows.step(&tab, true), Some(AppCommand::SelectAnchor(EntityAnchor::Frame(f))) if f == id)
    );
    tab.select_anchor(EntityAnchor::Frame(id), true);
    assert_eq!(rows.cursor(&tab), Some(rows.children_at));
    assert!(
        matches!(rows.step(&tab, true), Some(AppCommand::SelectAnchor(EntityAnchor::SubUnit(s))) if s == unit)
    );
    assert!(
        matches!(rows.branch(&tab, false), Some(AppCommand::SelectAnchor(EntityAnchor::Packet(p))) if p == packet)
    );
}

#[test]
fn a_linked_cursor_falls_back_to_its_parent_on_collapse_and_survives_reopening() {
    let mut tab = demo_tab();
    tab.list_tab = ListViewTab::MediaFrames;
    let parent = tab
        .session
        .frames
        .iter()
        .find(|f| !f.sub_units.is_empty())
        .unwrap();
    let id = parent.id;
    let unit = parent.sub_units[0];
    tab.select_anchor(EntityAnchor::SubUnit(unit), false);
    let mut cache = None;
    for expanded in [true, false, true] {
        tab.expanded_frame = expanded.then_some(id);
        let rows = ListRows::cached(&mut cache, &tab);
        let selected = rows.item(&tab, rows.cursor(&tab).unwrap()).unwrap();
        if expanded {
            assert!(
                matches!(selected, ListDisplayRow::Linked { target: RecordLink::Unit(selected_unit), .. } if selected_unit == unit)
            );
        } else {
            assert!(matches!(selected, ListDisplayRow::Frame { frame_id, .. } if frame_id == id));
        }
        assert_eq!(tab.selection.anchor, EntityAnchor::SubUnit(unit));
    }
}
