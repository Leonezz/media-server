use bytes::{Buf, Bytes, BytesMut};
use mpegts_formats::{
    AdaptationField, AdaptationFieldControl, M2tsPacket, MpegTsFormatError, OpusAudioHeader,
    PCR_BASE_MASK_33, PatProgram, PatSection, Pcr, PesHeader, PesPacket, Pid, PmtSection,
    PmtStream, ScramblingControl, TS_204_PACKET_LEN, TS_PACKET_LEN, TS_SYNC_BYTE, Timestamp33,
    Ts204Packet, TsDescriptor, TsPacket, TsPacketStride, detect_ts_stride,
    detect_ts_stride_streaming, find_sync_offset, stream_id, stream_type,
};
use wire_codec::crc::crc32_mpeg2;
use wire_codec::{
    BitHit, ByteWriter, InspectLabel, InspectValues, NodeStatus, RefOrigin, RefRole, SyntaxNode,
    SyntaxTree, ValueKey, ValueStatus, WireDecode, WireEncode, WireInspect,
};

#[path = "inspect_and_wire/vvc.rs"]
mod vvc;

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
fn ts_header_controls_preserve_all_assigned_and_user_defined_codes() {
    for (scrambling, mode) in [
        (0x00, ScramblingControl::NotScrambled),
        (0x40, ScramblingControl::UserDefined01),
        (0x80, ScramblingControl::UserDefined10),
        (0xc0, ScramblingControl::UserDefined11),
    ] {
        for (adaptation, layout) in [
            (0x10, AdaptationFieldControl::PayloadOnly),
            (0x20, AdaptationFieldControl::AdaptationOnly),
            (0x30, AdaptationFieldControl::AdaptationAndPayload),
        ] {
            let mut raw = [0xff; 188];
            raw[..4].copy_from_slice(&[0x47, 0x01, 0x00, scrambling | adaptation]);
            match adaptation {
                0x20 => raw[4..6].copy_from_slice(&[183, 0]),
                0x30 => raw[4] = 0,
                _ => {}
            }
            let packet = TsPacket::decode_exact(&raw[..]).unwrap();
            let report = TsPacket::inspect_slice(&raw);
            assert_eq!(report.parsed.unwrap(), packet);
            assert_eq!(packet.transport_scrambling_control, mode);
            assert_eq!(packet.adaptation_field_control, layout);
            assert_eq!(&encode_bytes(&packet)[..], &raw);
            assert_contiguous_coverage(&report.tree);

            for (path, start, code, expected, clause) in [
                (
                    "header.header_bits.transport_scrambling_control",
                    24,
                    scrambling >> 6,
                    mode.value_info(),
                    "Table 2-4",
                ),
                (
                    "header.header_bits.adaptation_field_control",
                    26,
                    adaptation >> 4,
                    layout.value_info(),
                    "Table 2-5",
                ),
            ] {
                let node = report.tree.find_by_path(path).unwrap();
                assert_eq!(node.span.start.to_wire_bits(), start);
                assert_eq!(node.span.effective_bits, 2);
                assert_eq!(
                    report.tree.node_at_bit(node.span.start),
                    BitHit::Node(node.id)
                );
                let info = node.value_info().unwrap();
                assert_eq!(Some(info), expected);
                assert_eq!(info.key, ValueKey::Exact(u64::from(code)));
                assert!(info.summary.is_some());
                assert_eq!(
                    info.status,
                    if start == 24 && scrambling != 0 {
                        assert_eq!(info.label, "User-defined");
                        ValueStatus::Private
                    } else {
                        ValueStatus::Assigned
                    }
                );
                assert!(node.semantics().sources().any(|(origin, source)| {
                    origin == RefOrigin::Table
                        && *source
                            == media_standards::ISO_13818_1_2022
                                .reference(RefRole::ValueTable, Some(clause))
                }));
            }
        }
    }
    assert!(ScramblingControl::TABLE.lookup(4).is_none());
    assert!(AdaptationFieldControl::TABLE.lookup(4).is_none());
    assert!(AdaptationFieldControl::try_from_bits(4).is_err());
}

#[test]
fn transport_pid_and_bluray_copy_codes_use_the_encoded_bits() {
    for (pid, label, status) in [
        (0x0000_u16, "PAT", ValueStatus::Assigned),
        (0x0004, "Adaptive streaming", ValueStatus::Assigned),
        (0x0005, "Reserved", ValueStatus::Reserved),
        (0x000f, "Reserved", ValueStatus::Reserved),
        (0x0010, "Assignable PID", ValueStatus::Dynamic),
        (0x1ffe, "Assignable PID", ValueStatus::Dynamic),
        (0x1fff, "Null packet", ValueStatus::Assigned),
    ] {
        let [hi, lo] = pid.to_be_bytes();
        let mut raw = [0xff; 188];
        raw[..4].copy_from_slice(&[0x47, hi, lo, 0x10]);
        let report = TsPacket::inspect_slice(&raw);
        assert_eq!(report.parsed.unwrap().pid.get(), pid);
        let node = report.tree.find_by_path("header.header_bits.pid").unwrap();
        let info = node.value_info().unwrap();
        assert_eq!((info.label, info.status), (label, status));
        assert_eq!(Some(info), Pid::TABLE.lookup(u64::from(pid)));
    }
    assert!(Pid::TABLE.lookup(0x2000).is_none());

    for (bits, expected) in [
        (0, "Unencrypted"),
        (0x40, "Reserved"),
        (0x80, "Reserved"),
        (0xc0, "Encrypted"),
    ] {
        let mut raw = [0xff; 192];
        raw[..8].copy_from_slice(&[bits | 0x3f, 0xff, 0xff, 0xff, 0x47, 0, 0, 0x10]);
        let report = M2tsPacket::inspect_slice(&raw);
        assert_eq!(report.parsed.unwrap().copy_permission_indicator, bits >> 6);
        let node = report
            .tree
            .find_by_path("tp_extra_header.copy_permission_indicator")
            .unwrap();
        assert_eq!(node.value_info().unwrap().label, expected);
        assert!(node.semantics().refs().any(|r| {
            r.spec == &media_standards::AACS_BD_PRERECORDED_0953 && r.clause == Some("Table 7-1")
        }));
    }
}

#[test]
fn truncated_ts_header_cannot_supply_scrambling_or_adaptation_codes() {
    let prefix = [0x47, 0x01, 0x00];
    let report = TsPacket::inspect_slice(&prefix);
    assert!(
        TsPacket::decode_exact(&prefix[..])
            .unwrap_err()
            .is_truncated()
    );
    assert!(report.parsed.unwrap_err().is_truncated());
    let bits = report.tree.find_by_path("header.header_bits").unwrap();
    assert_eq!(bits.status, NodeStatus::Truncated);
    assert!(
        report
            .tree
            .nodes
            .iter()
            .all(|node| node.value_info().is_none())
    );
}

#[test]
fn ts_packet_with_adaptation_pcr_and_stuffing_has_contiguous_inspect_tree() {
    let af = AdaptationField {
        discontinuity_indicator: true,
        random_access_indicator: true,
        pcr: Some(Pcr::new(12_345_678, 123).unwrap()),
        opcr: Some(Pcr::new(500, 45).unwrap()),
        splice_countdown: Some(-5),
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
    )
    .unwrap();
    let pat_raw = encode_bytes(&pat);
    assert_eq!(crc32_mpeg2(&pat_raw), 0);
    let pat_report = PatSection::inspect_bytes(pat_raw.clone());
    assert_eq!(pat_report.parsed.unwrap(), pat);
    assert_contiguous_coverage(&pat_report.tree);
    let pat_prog_pid = pat_report
        .tree
        .find_by_path("body.program[1].program_bits.pid")
        .unwrap();
    assert_eq!(
        pat_report.tree.node_at_bit(pat_prog_pid.span.start),
        BitHit::Node(pat_prog_pid.id)
    );
    assert_eq!(pat_prog_pid.span.effective_bits, 13);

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
    let pmt_es_pid = pmt_report
        .tree
        .find_by_path("body.stream[1].pid_bits.elementary_pid")
        .unwrap();
    assert_eq!(
        pmt_report.tree.node_at_bit(pmt_es_pid.span.start),
        BitHit::Node(pmt_es_pid.id)
    );
    assert_eq!(pmt_es_pid.span.effective_bits, 13);
}

#[test]
fn pes_header_and_opus_control_header_inspect_and_prefix_equivalence() {
    let header = PesHeader::with_timestamps(
        stream_id::VIDEO_MIN,
        128,
        Some(Timestamp33::new_masked((1u64 << 33) - 10)),
        Some(Timestamp33::new_masked(42)),
        true,
    )
    .unwrap();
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
    let pts_node = report
        .tree
        .find_by_path("header.optional_fields.pts")
        .unwrap();
    assert_eq!(pts_node.span.byte_range().len(), 5);
    for (path, label) in [
        ("header.optional_fields.pts.guard", "PtsWithDts"),
        ("header.optional_fields.dts.guard", "Dts"),
        ("header.flags_byte_2.pts_dts_flags", "PtsAndDts"),
    ] {
        assert_eq!(
            report
                .tree
                .find_by_path(path)
                .unwrap()
                .value_info()
                .unwrap()
                .label,
            label
        );
    }
    let dts_node = report
        .tree
        .find_by_path("header.optional_fields.dts")
        .unwrap();
    assert_eq!(
        report.tree.node_at_bit(dts_node.span.start),
        BitHit::Node(
            report
                .tree
                .find_by_path("header.optional_fields.dts.guard")
                .unwrap()
                .id
        )
    );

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
fn pes_rejects_a_decoding_timestamp_without_a_presentation_timestamp() {
    let dts = Some(Timestamp33::new_masked(10));
    assert!(matches!(
        PesHeader::with_timestamps(stream_id::VIDEO_MIN, 1, None, dts, false),
        Err(MpegTsFormatError::ForbiddenPtsDtsFlags)
    ));
    let mut header = PesHeader::with_timestamps(stream_id::VIDEO_MIN, 1, dts, dts, false).unwrap();
    header.pts = None;
    let mut buffer = BytesMut::from(&[0xee][..]);
    assert!(matches!(
        header.encode(&mut ByteWriter::new(&mut buffer)),
        Err(MpegTsFormatError::ForbiddenPtsDtsFlags)
    ));
    assert_eq!(buffer.as_ref(), &[0xee]);
}

#[test]
fn pes_timestamp_fields_share_a_checked_incremental_wire_boundary() {
    let raw = [0, 0, 1, 0xe0, 0, 8, 0x80, 0x80, 5, 0x21, 0, 1, 0, 1];
    let report = PesHeader::inspect_slice(&raw);
    let plain = PesHeader::decode_exact(&raw[..]).unwrap();
    assert_eq!(report.parsed.unwrap(), plain);
    assert_eq!(plain.pts.unwrap().get(), 0);
    assert_eq!(&encode_bytes(&plain)[..], raw);
    assert_contiguous_coverage(&report.tree);
    for cut in 0..raw.len() {
        assert!(PesHeader::decode_exact(&raw[..cut]).is_err(), "cut {cut}");
        assert!(PesHeader::inspect_slice(&raw[..cut]).parsed.is_err());
    }
    for (offset, mask, path) in [
        (9, 0x10, "optional_fields.pts.guard"),
        (9, 1, "optional_fields.pts.marker_1"),
        (11, 1, "optional_fields.pts.marker_2"),
        (13, 1, "optional_fields.pts.marker_3"),
    ] {
        let mut broken = raw;
        broken[offset] ^= mask;
        let report = PesHeader::inspect_slice(&broken);
        assert!(matches!(
            report.parsed,
            Err(MpegTsFormatError::PesMarkerBits)
        ));
        assert!(matches!(
            PesHeader::decode_exact(&broken[..]),
            Err(MpegTsFormatError::PesMarkerBits)
        ));
        let field = report.tree.find_by_path(path).unwrap();
        assert_eq!(field.status, NodeStatus::Invalid);
        assert_eq!(field.span.byte_range(), offset..offset + 1);
    }
}

#[test]
fn forbidden_values_and_writer_rollback_preserve_existing_prefix() {
    // Forbidden adaptation_field_control == 0b00
    let mut raw = [0u8; TS_PACKET_LEN];
    raw[0] = TS_SYNC_BYTE;
    raw[3] = 0x00;
    let rep = TsPacket::inspect_slice(&raw);
    for result in [rep.parsed, TsPacket::decode_exact(&raw[..])] {
        assert!(matches!(
            result,
            Err(MpegTsFormatError::ForbiddenAdaptationControl)
        ));
    }
    let afc_node = rep
        .tree
        .find_by_path("header.header_bits.adaptation_field_control")
        .unwrap();
    assert_eq!(afc_node.status, NodeStatus::Invalid);
    assert_eq!(afc_node.span.start.to_wire_bits(), 26);
    assert_eq!(afc_node.span.effective_bits, 2);
    assert_eq!(
        afc_node.value_info(),
        AdaptationFieldControl::TABLE.lookup(0)
    );
    assert_eq!(afc_node.value_info().unwrap().status, ValueStatus::Reserved);

    // Forbidden pts_dts_flags == 0b01
    let bad_pes = [0x00, 0x00, 0x01, 0xE0, 0x00, 0x08, 0x80, 0x40, 0x00];
    let pes_rep = PesHeader::inspect_slice(&bad_pes);
    assert!(pes_rep.parsed.is_err());
    let flag_node = pes_rep
        .tree
        .find_by_path("flags_byte_2.pts_dts_flags")
        .unwrap();
    assert_eq!(flag_node.status, NodeStatus::Invalid);
    assert_eq!(
        flag_node.value_info().unwrap().status,
        ValueStatus::Forbidden
    );
    assert_eq!(
        pes_rep
            .tree
            .find_by_path("stream_id")
            .unwrap()
            .value_info()
            .unwrap()
            .label,
        "Video stream"
    );

    // ByteWriter::transaction rollback on encode error
    let bad_pkt = TsPacket {
        transport_error_indicator: false,
        payload_unit_start_indicator: false,
        transport_priority: false,
        pid: Pid::new(0x0100).unwrap(),
        transport_scrambling_control: ScramblingControl::NotScrambled,
        adaptation_field_control: AdaptationFieldControl::PayloadOnly,
        continuity_counter: 0,
        adaptation_field: None,
        payload: Bytes::from_static(&[0x00; 10]), // wrong length!
    };
    let mut out = BytesMut::from(&[0xCA, 0xFE][..]);
    assert!(bad_pkt.encode(&mut ByteWriter::new(&mut out)).is_err());
    assert_eq!(&out[..], &[0xCA, 0xFE]);

    // has_payload() && payload.is_empty() must be rejected even if adaptation fills 184 bytes.
    let empty_payload_pkt = TsPacket {
        transport_error_indicator: false,
        payload_unit_start_indicator: false,
        transport_priority: false,
        pid: Pid::new(0x0100).unwrap(),
        transport_scrambling_control: ScramblingControl::NotScrambled,
        adaptation_field_control: AdaptationFieldControl::AdaptationAndPayload,
        continuity_counter: 0,
        adaptation_field: Some(AdaptationField {
            stuffing_len: 182,
            ..AdaptationField::default()
        }),
        payload: Bytes::new(),
    };
    assert!(
        empty_payload_pkt
            .encode(&mut ByteWriter::new(&mut BytesMut::new()))
            .is_err()
    );
}

#[test]
fn p2_2_bounded_lengths_stuffing_pcr_pat_and_non_video_unbounded_pes() {
    // 1. Pcr::new rejects base > 33 bits.
    assert!(matches!(
        Pcr::new(PCR_BASE_MASK_33 + 1, 0),
        Err(MpegTsFormatError::InvalidPcrBase { .. })
    ));

    // 2. PatSection::new rejects oversized program lists.
    let too_many = (0..260)
        .map(|i| PatProgram {
            program_number: i + 1,
            pid: Pid::new(0x100 + i).unwrap(),
        })
        .collect();
    assert!(matches!(
        PatSection::new(1, 0, too_many),
        Err(MpegTsFormatError::SectionLengthOutOfBounds { .. })
    ));

    // 3. AdaptationField with pcr_flag=1 but af_len=3 must be Invalid (not Truncated).
    let mut bad_af = [0xFFu8; TS_PACKET_LEN];
    bad_af[0] = TS_SYNC_BYTE;
    bad_af[1] = 0x01;
    bad_af[2] = 0x00;
    bad_af[3] = 0x30; // AdaptationAndPayload
    bad_af[4] = 3; // too small for flags (1B) + PCR (6B)
    bad_af[5] = 0x10; // pcr_flag
    let af_rep = TsPacket::inspect_slice(&bad_af);
    assert!(matches!(
        af_rep.parsed,
        Err(MpegTsFormatError::AdaptationFieldBodyTooShort { flag: "pcr", .. })
    ));
    assert_ne!(af_rep.tree.root().unwrap().status, NodeStatus::Truncated);

    // 4. AdaptationField transport_private_data_length overflow must be Invalid (not Truncated).
    let mut bad_priv = [0xFFu8; TS_PACKET_LEN];
    bad_priv[0] = TS_SYNC_BYTE;
    bad_priv[1] = 0x01;
    bad_priv[2] = 0x00;
    bad_priv[3] = 0x30;
    bad_priv[4] = 4; // flags (1B) + priv_len (1B) + 2 bytes avail
    bad_priv[5] = 0x02; // transport_private_data_flag
    bad_priv[6] = 10; // declares 10 > 2
    let priv_rep = TsPacket::inspect_slice(&bad_priv);
    assert!(matches!(
        priv_rep.parsed,
        Err(MpegTsFormatError::AdaptationPrivateDataLength { .. })
    ));

    // 5. PMT with truncated trailing ES entry inside bounded section body must be Invalid.
    let mut bad_pmt = vec![
        0x02, 0xB0, 16, 0x00, 0x01, 0xC1, 0x00, 0x00, 0xE1, 0x00, 0xF0, 0x00, 0x1B, 0xE1, 0x00,
    ];
    let crc = crc32_mpeg2(&bad_pmt);
    bad_pmt.extend_from_slice(&crc.to_be_bytes());
    let pmt_rep = PmtSection::inspect_slice(&bad_pmt);
    assert!(matches!(
        pmt_rep.parsed,
        Err(MpegTsFormatError::SectionTrailingBytes { remaining: 3 })
    ));

    // 6. PES rejects pes_packet_length == 0 on non-video stream_id (e.g. audio 0xC0).
    let audio_unbounded =
        PesHeader::with_timestamps(stream_id::AUDIO_MIN, 70_000, None, None, true);
    assert!(matches!(
        audio_unbounded,
        Err(MpegTsFormatError::PayloadOverflow { .. })
    ));
    const WIRE_AUDIO_ZERO: [u8; 9] = [0x00, 0x00, 0x01, 0xC0, 0x00, 0x00, 0x80, 0x00, 0x00];
    assert!(matches!(
        PesHeader::decode_exact(Bytes::from_static(&WIRE_AUDIO_ZERO)),
        Err(MpegTsFormatError::UnboundedNonVideoPes { stream_id: 0xC0 })
    ));

    // 7. PES validates optional flag lengths (escr_flag needs 6 bytes) and records stuffing_bytes.
    const SHORT_ESCR: [u8; 11] = [
        0x00, 0x00, 0x01, 0xE0, 0x00, 0x05, 0x80, 0x20, 0x02, 0x00, 0x00,
    ];
    assert!(matches!(
        PesHeader::decode_exact(Bytes::from_static(&SHORT_ESCR)),
        Err(MpegTsFormatError::PesOptionalFieldsTruncated {
            needed: 6,
            declared: 2
        })
    ));
    let with_stuffing = [
        0x00, 0x00, 0x01, 0xE0, 0x00, 0x05, 0x80, 0x00, 0x02, 0xFF, 0xFF,
    ];
    let stuff_rep = PesHeader::inspect_slice(&with_stuffing);
    assert!(stuff_rep.parsed.is_ok());
    assert_contiguous_coverage(&stuff_rep.tree);
    let stuff_node = stuff_rep
        .tree
        .find_by_path("optional_fields.stuffing_bytes")
        .unwrap();
    assert_eq!(stuff_node.span.byte_range(), 9..11);
}

#[test]
fn streaming_stride_rejects_short_modulo_and_supports_ts204() {
    // 2 packets of 192-byte M2TS must NOT lock in streaming mode (requires >= 3).
    let (ts, _) = TsPacket::pack_payload(Pid::PAT, true, 0, None, &[0x00, 0x01]).unwrap();
    let m2ts = M2tsPacket {
        copy_permission_indicator: 0,
        arrival_time_stamp: 100,
        packet: ts.clone(),
    };
    let m2ts_raw = encode_bytes(&m2ts);
    let mut two_m2ts = Vec::with_capacity(m2ts_raw.len() * 2);
    two_m2ts.extend_from_slice(&m2ts_raw);
    two_m2ts.extend_from_slice(&m2ts_raw);
    assert_eq!(detect_ts_stride_streaming(&two_m2ts), None);
    assert_eq!(
        detect_ts_stride(&two_m2ts),
        Some((TsPacketStride::M2ts192, 0))
    );

    // 204-byte DVB TS with 16-byte RS parity consumed via transient rs_parity.
    let ts204 = Ts204Packet { packet: ts };
    let ts204_raw = encode_bytes(&ts204);
    assert_eq!(ts204_raw.len(), TS_204_PACKET_LEN);
    let rep = Ts204Packet::inspect_bytes(ts204_raw.clone());
    assert_eq!(rep.parsed.unwrap(), ts204);
    assert_contiguous_coverage(&rep.tree);
    let rs = rep.tree.find_by_path("rs_parity").unwrap();
    assert_eq!(rs.span.byte_range(), 188..204);

    let mut stream204 = vec![0xAA; 9];
    for _ in 0..3 {
        stream204.extend_from_slice(&ts204_raw);
    }
    assert_eq!(
        detect_ts_stride_streaming(&stream204),
        Some((TsPacketStride::Ts204, 9))
    );
}
