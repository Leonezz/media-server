use bytes::{Buf, Bytes, BytesMut};
use mpegts_formats::{
    AdaptationField, AdaptationFieldControl, M2tsPacket, OpusAudioHeader, PatProgram, PatSection,
    Pcr, PesHeader, PesPacket, Pid, PmtSection, PmtStream, TS_PACKET_LEN, TS_SYNC_BYTE,
    Timestamp33, TsDescriptor, TsPacket, TsPacketStride, crc32_mpeg2, detect_ts_stride,
    find_sync_offset, stream_id, stream_type,
};
use wire_codec::{
    BitHit, ByteWriter, NodeStatus, SyntaxNode, SyntaxTree, WireDecode, WireEncode, WireInspect,
};

fn encode_bytes<T: WireEncode>(value: &T) -> Bytes
where
    <T as WireEncode>::Error: std::fmt::Debug,
{
    let mut buf = BytesMut::new();
    value.encode(&mut ByteWriter::new(&mut buf)).unwrap();
    buf.freeze()
}

fn assert_contiguous_coverage(tree: &SyntaxTree) {
    assert!(
        !tree.output_budget_exhausted,
        "syntax tree output budget exhausted"
    );
    let root = tree.root().expect("missing root node");
    assert_eq!(root.status, NodeStatus::Ok, "root status not Ok");
    assert_children_cover(tree, root);
}

fn assert_children_cover(tree: &SyntaxTree, parent: &SyntaxNode) {
    let children: Vec<&SyntaxNode> = tree
        .nodes
        .iter()
        .filter(|n| n.parent == Some(parent.id) && n.role() != wire_codec::FieldRole::Computed)
        .collect();
    if children.is_empty() {
        return;
    }
    let mut cursor = parent.span.start.to_wire_bits();
    for child in children {
        let start = child.span.start.to_wire_bits();
        let end = child.span.end.to_wire_bits();
        assert_eq!(
            start, cursor,
            "gap or overlap before child {:?} under {:?} (expected bit {cursor}, got {start})",
            child.desc.name, parent.desc.name
        );
        assert!(
            end <= parent.span.end.to_wire_bits(),
            "child {:?} overflows parent {:?}",
            child.desc.name,
            parent.desc.name
        );
        cursor = end;
        assert_children_cover(tree, child);
    }
    assert_eq!(
        cursor,
        parent.span.end.to_wire_bits(),
        "trailing gap inside {:?} (covered up to bit {cursor}, parent ends at {})",
        parent.desc.name,
        parent.span.end.to_wire_bits()
    );
}

#[test]
fn ts_packet_with_adaptation_pcr_and_stuffing_has_contiguous_inspect_tree() {
    let af = AdaptationField {
        discontinuity_indicator: true,
        random_access_indicator: true,
        pcr_flag: true,
        pcr: Some(Pcr::new(12_345_678, 123).unwrap()),
        opcr_flag: true,
        opcr: Some(Pcr::new(500, 45).unwrap()),
        splicing_point_flag: true,
        splice_countdown: Some(-5),
        transport_private_data_flag: true,
        transport_private_data: Some(Bytes::from_static(&[0xDE, 0xAD])),
        ..AdaptationField::default()
    };
    let (pkt, taken) =
        TsPacket::pack_payload(Pid::new(0x0100).unwrap(), true, 7, Some(af), &[0xAA; 100]).unwrap();
    assert_eq!(taken, 100);
    assert_eq!(
        pkt.adaptation_field_control,
        AdaptationFieldControl::AdaptationAndPayload
    );
    let raw = encode_bytes(&pkt);
    assert_eq!(raw.len(), TS_PACKET_LEN);

    let report = TsPacket::inspect_bytes(raw.clone());
    assert_eq!(report.parsed.unwrap(), pkt);
    assert_contiguous_coverage(&report.tree);

    let pid_node = report.tree.find_by_path("header.header_bits.pid").unwrap();
    assert_eq!(pid_node.span.start.to_wire_bits(), 11);
    assert_eq!(pid_node.span.effective_bits, 13);
    assert_eq!(
        report.tree.node_at_bit(pid_node.span.start),
        BitHit::Node(pid_node.id)
    );

    let pcr_ext = report
        .tree
        .find_by_path("adaptation_field.pcr.extension")
        .unwrap();
    assert_eq!(pcr_ext.span.effective_bits, 9);

    let stuffing = report
        .tree
        .find_by_path("adaptation_field.stuffing")
        .unwrap();
    assert_eq!(
        stuffing.span.byte_range().len(),
        pkt.adaptation_field.unwrap().stuffing_len
    );

    let payload = report.tree.find_by_path("payload").unwrap();
    assert_eq!(payload.span.byte_range(), 88..188);

    // Byte-by-byte truncation check.
    for cut in 0..raw.len() {
        let short = raw.slice(..cut);
        let r = TsPacket::inspect_bytes(short.clone());
        let plain = TsPacket::decode_exact(short);
        assert!(r.parsed.is_err() && plain.is_err());
        assert_eq!(
            r.tree.root().unwrap().status,
            NodeStatus::Truncated,
            "cut {cut}"
        );
    }

    // Bad sync byte must report SyncLoss and pin diagnostic to sync_byte.
    let mut bad = raw.to_vec();
    bad[0] = 0x48;
    let err = TsPacket::decode_exact(Bytes::from(bad.clone())).unwrap_err();
    assert!(err.is_sync_loss());
    let bad_report = TsPacket::inspect_slice(&bad);
    let sync = bad_report.tree.find_by_path("header.sync_byte").unwrap();
    assert_eq!(sync.status, NodeStatus::Invalid);
    assert_eq!(bad_report.tree.diagnostics[0].node_id, sync.id);
}

#[test]
fn ts_packet_edge_lengths_183_and_182_and_0_roundtrip() {
    for len in [0usize, 1, 181, 182, 183, 184] {
        let input = vec![0x5Au8; len];
        let (pkt, taken) =
            TsPacket::pack_payload(Pid::new(0x0101).unwrap(), false, 3, None, &input).unwrap();
        assert_eq!(taken, len);
        let raw = encode_bytes(&pkt);
        assert_eq!(raw.len(), TS_PACKET_LEN);
        let decoded = TsPacket::decode_exact(raw.clone()).unwrap();
        assert_eq!(decoded.payload.len(), len);
        assert_eq!(&decoded.payload[..], &input[..]);
        let report = TsPacket::inspect_bytes(raw);
        assert_contiguous_coverage(&report.tree);
    }
}

#[test]
fn m2ts_packet_and_stride_resync() {
    let (ts, _) = TsPacket::pack_payload(Pid::PAT, true, 0, None, &[0x00, 0x01, 0x02]).unwrap();
    let m2ts = M2tsPacket {
        copy_permission_indicator: 2,
        arrival_time_stamp: 0x1234_5678,
        packet: ts,
    };
    let raw = encode_bytes(&m2ts);
    assert_eq!(raw.len(), 192);
    let report = M2tsPacket::inspect_bytes(raw.clone());
    assert_eq!(report.parsed.unwrap(), m2ts);
    assert_contiguous_coverage(&report.tree);

    let mut stream = vec![0xEE; 17];
    for _ in 0..3 {
        stream.extend_from_slice(&raw);
    }
    assert_eq!(
        detect_ts_stride(&stream),
        Some((TsPacketStride::M2ts192, 17))
    );
    assert_eq!(
        find_sync_offset(&stream, TsPacketStride::M2ts192, 3),
        Some(17)
    );

    let mut ts_stream = vec![0x99; 5];
    let ts_raw = encode_bytes(&m2ts.packet);
    for _ in 0..3 {
        ts_stream.extend_from_slice(&ts_raw);
    }
    assert_eq!(
        detect_ts_stride(&ts_stream),
        Some((TsPacketStride::Ts188, 5))
    );
}

#[test]
fn pat_and_pmt_crc32_verification_and_pinning() {
    let pat = PatSection::new(
        1,
        2,
        vec![
            PatProgram {
                program_number: 0,
                pid: Pid::new(0x0010).unwrap(),
            },
            PatProgram {
                program_number: 1,
                pid: Pid::new(0x1000).unwrap(),
            },
        ],
    );
    let pat_raw = encode_bytes(&pat);
    assert_eq!(crc32_mpeg2(&pat_raw), 0);
    let pat_report = PatSection::inspect_bytes(pat_raw.clone());
    assert_eq!(pat_report.parsed.unwrap(), pat);
    assert_contiguous_coverage(&pat_report.tree);

    let mut bad_pat = pat_raw.to_vec();
    *bad_pat.last_mut().unwrap() ^= 0x01;
    let bad_pat_report = PatSection::inspect_slice(&bad_pat);
    assert!(bad_pat_report.parsed.is_err());
    let crc_node = bad_pat_report.tree.find_by_path("crc32").unwrap();
    assert_eq!(crc_node.status, NodeStatus::Invalid);
    assert_eq!(bad_pat_report.tree.diagnostics[0].node_id, crc_node.id);

    let pmt = PmtSection::new(
        1,
        0,
        Pid::new(0x0100).unwrap(),
        vec![TsDescriptor::registration(*b"HDMV")],
        vec![
            PmtStream {
                stream_type: stream_type::AVC,
                elementary_pid: Pid::new(0x0100).unwrap(),
                descriptors: vec![],
            },
            PmtStream {
                stream_type: stream_type::PES_PRIVATE_DATA,
                elementary_pid: Pid::new(0x0101).unwrap(),
                descriptors: vec![
                    TsDescriptor::registration(*b"Opus"),
                    TsDescriptor::opus_extension(2),
                ],
            },
        ],
    )
    .unwrap();
    assert_eq!(pmt.streams[1].opus_channel_config_code(), Some(2));
    let pmt_raw = encode_bytes(&pmt);
    assert_eq!(crc32_mpeg2(&pmt_raw), 0);
    let pmt_report = PmtSection::inspect_bytes(pmt_raw);
    assert_eq!(pmt_report.parsed.unwrap(), pmt);
    assert_contiguous_coverage(&pmt_report.tree);
}

#[test]
fn pes_header_and_opus_control_header_inspect_and_prefix_equivalence() {
    let header = PesHeader::with_timestamps(
        stream_id::VIDEO_MIN,
        128,
        Some(Timestamp33::new_masked((1u64 << 33) - 10)),
        Some(Timestamp33::new_masked(42)),
        true,
    );
    let pes = PesPacket {
        header,
        payload: Bytes::from(vec![0x11; 128]),
    };
    let mut raw = BytesMut::from(&encode_bytes(&pes)[..]);
    raw.extend_from_slice(&[0x47, 0xFF]); // trailing bytes
    let raw = raw.freeze();

    let (plain, rem_plain) = PesPacket::decode_prefix(raw.clone()).unwrap();
    let (report, rem_trace) = PesPacket::inspect_prefix(raw);
    assert_eq!(report.parsed.unwrap(), plain);
    assert_eq!(rem_plain.remaining(), 2);
    assert_eq!(rem_trace.len(), 2);
    assert_contiguous_coverage(&report.tree);

    let opus_hdr = OpusAudioHeader {
        start_trim_flag: true,
        end_trim_flag: true,
        control_extension_flag: true,
        au_size: 512,
        start_trim: Some(312),
        end_trim: Some(120),
        control_extension_data: Some(Bytes::from_static(&[0x01, 0x02])),
    };
    let opus_raw = encode_bytes(&opus_hdr);
    let opus_report = OpusAudioHeader::inspect_bytes(opus_raw);
    assert_eq!(opus_report.parsed.unwrap(), opus_hdr);
    assert_contiguous_coverage(&opus_report.tree);
}

#[test]
fn forbidden_values_and_writer_rollback_preserve_existing_prefix() {
    // Forbidden adaptation_field_control == 0b00
    let mut raw = [0u8; TS_PACKET_LEN];
    raw[0] = TS_SYNC_BYTE;
    raw[3] = 0x00;
    let rep = TsPacket::inspect_slice(&raw);
    assert!(rep.parsed.is_err());
    let afc_node = rep
        .tree
        .find_by_path("header.header_bits.adaptation_field_control")
        .unwrap();
    assert_eq!(afc_node.status, NodeStatus::Invalid);

    // Forbidden pts_dts_flags == 0b01
    let bad_pes = [0x00, 0x00, 0x01, 0xE0, 0x00, 0x08, 0x80, 0x40, 0x00];
    let pes_rep = PesHeader::inspect_slice(&bad_pes);
    assert!(pes_rep.parsed.is_err());
    let flag_node = pes_rep
        .tree
        .find_by_path("flags_byte_2.pts_dts_flags")
        .unwrap();
    assert_eq!(flag_node.status, NodeStatus::Invalid);

    // ByteWriter::transaction rollback on encode error
    let bad_pkt = TsPacket {
        transport_error_indicator: false,
        payload_unit_start_indicator: false,
        transport_priority: false,
        pid: Pid::new(0x0100).unwrap(),
        transport_scrambling_control: mpegts_formats::ScramblingControl::NotScrambled,
        adaptation_field_control: AdaptationFieldControl::PayloadOnly,
        continuity_counter: 0,
        adaptation_field: None,
        payload: Bytes::from_static(&[0x00; 10]), // wrong length!
    };
    let mut out = BytesMut::from(&[0xCA, 0xFE][..]);
    assert!(bad_pkt.encode(&mut ByteWriter::new(&mut out)).is_err());
    assert_eq!(&out[..], &[0xCA, 0xFE]);
}
