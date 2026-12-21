use tokio_util::bytes::{BufMut, BytesMut};
use wire_codec::{BitHit, BitPos, NodeStatus, SyntaxValue};

use crate::{
    AnalysisSession, ByteBacking, ClockDomain, EntityAnchor, FrameId, FrameKind, Inputs, PacketId,
    TrackKind, codecs, inspect_lineage_node, targets,
};

// Independent MPEG-1 Layer III silence, with a distinguishable ancillary byte.
fn frame(tag: u8) -> Vec<u8> {
    let mut bytes = vec![0; 417];
    bytes[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0x00]);
    bytes[416] = tag;
    bytes
}

fn mpa(seq: u16, timestamp: u32, offset: u16, data: &[u8]) -> Vec<u8> {
    // One CSRC, a one-word extension, four-byte MPA header, two bytes of padding.
    let mut raw = vec![0xb1, 14];
    raw.put_u16(seq);
    raw.put_u32(timestamp);
    raw.put_u32(0x1122_3344);
    raw.put_u32(0x5566_7788);
    raw.extend_from_slice(&[0xbe, 0xde, 0, 1, 0x10, 0xaa, 0, 0]);
    raw.put_u16(0);
    raw.put_u16(offset);
    raw.extend_from_slice(data);
    raw.extend_from_slice(&[0, 2]);
    raw
}

fn capture(packets: &[(u16, Vec<u8>)]) -> AnalysisSession {
    let mut pcap = BytesMut::new();
    pcap.put_u32_le(0xa1b2c3d4);
    pcap.put_u16_le(2);
    pcap.put_u16_le(4);
    pcap.put_u64_le(0);
    pcap.put_u32_le(65_535);
    pcap.put_u32_le(101); // LINKTYPE_RAW
    for (index, (port, bytes)) in packets.iter().enumerate() {
        let length = 28 + bytes.len() as u16;
        pcap.put_u32_le(1 + index as u32 / 1000);
        pcap.put_u32_le(index as u32 % 1000 * 1000);
        pcap.put_u32_le(length.into());
        pcap.put_u32_le(length.into());
        pcap.put_u16(0x4500);
        pcap.put_u16(length);
        pcap.put_u32(0);
        pcap.put_u32(0x40110000);
        pcap.extend_from_slice(&[10, 0, 0, 1, 10, 0, 0, 2]);
        pcap.put_u16(*port);
        pcap.put_u16(8000);
        pcap.put_u16(length - 20);
        pcap.put_u16(0);
        pcap.extend_from_slice(bytes);
    }
    Inputs::from_bytes("audio.pcap", pcap.freeze(), None).unwrap()
}

#[test]
fn aggregate_keeps_each_coded_frame_its_packet_and_both_clocks() {
    let start = u32::MAX - 1300;
    let packet = [frame(1), frame(2)].concat();
    let session = capture(&[
        (5000, mpa(u16::MAX, start, 0, &packet)),
        (5000, mpa(0, start.wrapping_add(4702), 0, &frame(3))),
    ]);
    assert_eq!(session.tracks.len(), 1);
    let track = &session.tracks[0];
    assert_eq!(track.kind, TrackKind::Audio);
    assert_eq!(track.codec, codecs::MP3);
    assert_eq!(track.timescale, 90_000);
    assert_eq!(track.sample_rate, Some(44_100));
    assert_eq!(track.channels, Some(2));
    assert_eq!(session.frames.len(), 3);
    assert_eq!(
        session.packets[0].all_frame_ids().collect::<Vec<_>>(),
        [FrameId(0), FrameId(1)]
    );
    for (i, sample) in session.frames.iter().enumerate() {
        let pkt = &session.packets[i / 2];
        let offset = pkt.byte_range.start + 28 + i % 2 * 417;
        assert_eq!(sample.payload_range, offset..offset + 417);
        assert_eq!(sample.packet_ids, [pkt.id]);
        assert_eq!(sample.kind, FrameKind::Audio);
        assert_eq!(session.audio_configuration(sample.id), Some(sample.id));
        assert_eq!(session.audio_duration_us(sample.id), Some(26_123));
        assert_eq!(session.sample_binding(sample).discontinuity, Some(0));
        assert_eq!(
            session.sample_bytes(sample, 417).unwrap(),
            frame(i as u8 + 1)
        );
        let time = session.frame_time(sample.id).unwrap();
        assert_eq!(time.ticks, u64::from(start.wrapping_add(i as u32 * 2351)));
        assert_eq!(time.elapsed_ticks, i as i128 * 2351);
        assert_eq!(time.domain, ClockDomain::RtpClock { clock_rate: 90_000 });
    }
}

#[test]
fn reordered_fragments_bind_only_their_source_flow_and_omit_duplicates() {
    let original = frame(1);
    let last = mpa(0, 200, 301, &original[301..]);
    let session = capture(&[
        (5000, last.clone()),
        (5000, mpa(65534, 200, 0, &original[..2])),
        (5000, last),
        (5001, mpa(65535, 200, 0, &frame(2))), // same SSRC and timestamp
        (5000, mpa(65535, 200, 2, &original[2..301])),
    ]);
    assert_eq!(session.tracks.len(), 2);
    assert_eq!(session.frames.len(), 2);
    assert_ne!(session.packets[0].protocol, session.packets[3].protocol);
    assert_eq!(session.packets[0].protocol, session.packets[4].protocol);
    assert_eq!(session.packets[2].frame_id, None);
    assert!(session.packets[2].summary.contains("duplicate"));
    let id = session.packets[0].frame_id.unwrap();
    let sample = session.frame(id).unwrap();
    assert_eq!(
        session
            .packets
            .iter()
            .map(|p| p.seq.unwrap())
            .collect::<Vec<_>>(),
        [0, 65534, 0, 65535, 65535]
    );
    assert_eq!(sample.packet_ids, [PacketId(1), PacketId(4), PacketId(0)]);
    let ranges = [1, 4, 0].map(|i| {
        let packet = &session.packets[i];
        assert_eq!(packet.frame_id, Some(id));
        packet.byte_range.start + 28..packet.byte_range.end - 2
    });
    let packet = session.resolve_lineage(EntityAnchor::Packet(PacketId(0)));
    let packet = inspect_lineage_node(&session, packet.active_node().unwrap()).unwrap();
    assert_eq!(packet.target, targets::RTP_PACKET);
    assert_eq!(packet.error_message, None);
    let offset = packet
        .tree
        .find_by_path("payload.mpa_payload.frag_offset")
        .unwrap();
    assert_eq!(offset.span.byte_range(), 26..28);
    assert_eq!(offset.value, SyntaxValue::UInt(301));
    assert_eq!(
        packet.tree.node_at_bit(BitPos::new(27, 7)),
        BitHit::Node(offset.id)
    );
    let data = packet
        .tree
        .find_by_path("payload.mpa_payload.data")
        .unwrap();
    assert_eq!(data.span.byte_range(), 28..packet.raw_bytes.len() - 2);
    assert_eq!(&packet.raw_bytes[data.span.byte_range()], &original[301..]);
    assert_eq!(
        packet
            .tree
            .find_by_path("padding_bytes")
            .unwrap()
            .span
            .byte_range(),
        packet.raw_bytes.len() - 2..packet.raw_bytes.len()
    );
    assert_eq!(
        session.queries().sample_fragments(id),
        Some(ranges.as_slice())
    );
    assert_eq!(session.sample_ranges(sample), ranges);
    assert_eq!(session.sample_bytes(sample, 417).unwrap(), original);
    assert!(session.sample_bytes(sample, 416).is_err());
    let unit = session.sub_units_of(id)[0];
    assert_eq!(unit.byte_range, sample.payload_range);
    let stack = session.resolve_lineage(EntityAnchor::SubUnit(unit.id));
    let view = inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
    assert_eq!(view.target, targets::MP3_FRAME);
    assert_eq!(view.error_message, None);
    assert_eq!(view.raw_bytes, original);
    assert!(matches!(
        view.backing, ByteBacking::Reassembled { source_ranges, .. } if source_ranges == ranges
    ));
    assert_eq!(
        view.tree
            .find_by_path("main_data")
            .unwrap()
            .span
            .byte_range(),
        36..417
    );
}

#[test]
fn damaged_mpa_headers_retain_payload_diagnostics_within_rtp_padding() {
    let mut invalid = mpa(8, 0, 0, &frame(1));
    invalid[24] = 1;
    let mut short = mpa(9, 0, 0, &[]);
    short.remove(27);
    let session = capture(&[(5000, invalid), (5000, short)]);
    assert!(session.frames.is_empty());
    assert_eq!(session.tracks[0].sample_rate, None);
    assert_eq!(session.tracks[0].codec.id(), None);
    for (id, path, span, status) in [
        (0, "payload.mpa_payload.mbz", 24..26, NodeStatus::Invalid),
        (
            1,
            "payload.mpa_payload.frag_offset",
            26..27,
            NodeStatus::Truncated,
        ),
    ] {
        let stack = session.resolve_lineage(EntityAnchor::Packet(PacketId(id)));
        let view = inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
        assert!(view.error_message.is_some());
        let field = view.tree.find_by_path(path).unwrap();
        assert_eq!(field.status, status);
        assert_eq!(field.span.byte_range(), span);
        assert!(view.tree.diagnostics.iter().any(|d| d.node_id == field.id));
        assert_eq!(
            view.tree
                .find_by_path("padding_bytes")
                .unwrap()
                .span
                .byte_range(),
            view.raw_bytes.len() - 2..view.raw_bytes.len()
        );
    }
}

#[test]
fn in_band_configuration_change_starts_a_new_run_without_changing_the_rtp_clock() {
    let mut changed = vec![0; 384];
    changed[..4].copy_from_slice(&[0xff, 0xfb, 0x94, 0xc0]); // 48 kHz mono
    let session = capture(&[
        (5000, mpa(1, 0, 0, &frame(1))),
        (5000, mpa(2, 2351, 0, &changed)),
        (5000, mpa(3, 4511, 0, &changed)),
    ]);
    assert_eq!(session.frames.len(), 3);
    for (i, sample) in session.frames.iter().enumerate() {
        let codec_common::audio::AudioConfig::Mp3(config) =
            crate::effective_audio_config(&session, sample.id).unwrap()
        else {
            panic!("expected the in-band Layer III configuration")
        };
        assert_eq!(config.sample_rate(), if i == 0 { 44_100 } else { 48_000 });
        assert_eq!(config.channels(), if i == 0 { 2 } else { 1 });
        assert_eq!(
            session.audio_duration_us(sample.id),
            Some(if i == 0 { 26_123 } else { 24_000 })
        );
        assert_eq!(
            session.sample_binding(sample).discontinuity,
            Some(u64::from(i > 0))
        );
        assert_eq!(session.frame_time(sample.id).unwrap().denominator, 90_000);
    }
}

#[test]
fn incomplete_packets_invalid_crc_and_time_jumps_break_decode_history() {
    let a = frame(1);
    let mut invalid = frame(8);
    invalid[1] = 0xfa; // incorrect CRC for protected side information
    let session = capture(&[
        (5000, mpa(10, 0, 0, &a)),
        (5000, mpa(11, 2351, 0, &a[..100])),
        (5000, mpa(13, 2351, 250, &a[250..])),
        (5000, mpa(14, 4702, 0, &a)),
        (5000, mpa(15, 7053, 0, &invalid)),
        (5000, mpa(16, 9404, 0, &a)),
        (5000, mpa(17, 11755, 0, &a)),
        (5000, mpa(18, 70000, 0, &a)),
        (5000, mpa(19, 72351, 0, &a[..80])),
    ]);
    assert_eq!(session.frames.len(), 5);
    for (sample, epoch) in session.frames.iter().zip([0, 1, 2, 2, 3]) {
        assert_eq!(session.sample_binding(sample).discontinuity, Some(epoch));
        assert_eq!(session.sample_bytes(sample, 417).unwrap(), a);
    }
    for index in [1, 2, 4, 8] {
        assert_eq!(session.packets[index].frame_id, None);
        assert!(session.packets[index].summary.contains('['));
    }
    assert!(session.packets[2].summary.contains("rtp.sequence_gap"));
    assert!(session.packets[4].summary.contains("mp3.crc"));
    assert!(session.packets[8].summary.contains("incomplete MPA"));
}

#[test]
fn unbound_sdp_and_dynamic_payloads_do_not_install_an_audio_reader() {
    let signaling = b"RTSP/1.0 200 OK\r\nContent-Type: application/sdp\r\n\r\nv=0\r\nm=audio 8000 RTP/AVP 112\r\na=rtpmap:112 AC3/48000/6\r\n";
    let mut dynamic_mpa = mpa(1, 0, 0, &frame(1));
    dynamic_mpa[1] = 111;
    let mut dynamic_ac3 = vec![
        0x80,
        0x80 | 112,
        0,
        2,
        0,
        0,
        0,
        0,
        0x11,
        0x22,
        0x33,
        0x44,
        0,
        1,
    ];
    dynamic_ac3.extend_from_slice(include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../codec/ac3/tests/surround.ac3"
    )));
    let session = capture(&[
        (5000, signaling.to_vec()),
        (5000, dynamic_mpa),
        (5000, dynamic_ac3),
    ]);
    assert_eq!(session.signaling.len(), 1);
    assert!(
        session
            .frames
            .iter()
            .all(|frame| frame.kind != FrameKind::Audio)
    );
    for i in [1, 2] {
        let packet = &session.packets[i];
        assert!(packet.summary.contains("no SDP payload mapping"));
        let stack = session.resolve_lineage(EntityAnchor::Packet(packet.id));
        let view = inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
        assert!(view.tree.find_by_path("payload.mpa_payload").is_none());
        let sample = session.frame(packet.frame_id.unwrap()).unwrap();
        assert_eq!(sample.kind, FrameKind::Unit);
        assert_eq!(sample.codec.id(), None);
        assert_eq!(session.audio_configuration(sample.id), None);
    }
}
