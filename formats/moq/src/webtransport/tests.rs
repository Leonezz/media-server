use wire_codec::{BitHit, BitPos, NodeStatus, SyntaxValue, TextInspect};

use super::*;

fn request_headers() -> Vec<HeaderField> {
    vec![
        HeaderField::new(":method", "CONNECT"),
        HeaderField::new(":protocol", "webtransport-h3"),
        HeaderField::new(":scheme", "https"),
        HeaderField::new(":authority", "[::1]:4443"),
        HeaderField::new(":path", "/moq?mode=live"),
        HeaderField::new("wt-available-protocols", r#""moqt-23""#),
    ]
}

#[test]
fn control_stream_settings_have_the_published_draft17_codepoint() {
    // Independent QUIC varints. 16384 and WT_ENABLED each use four octets.
    let common = [1, 0, 6, 0x80, 0, 0x40, 0, 7, 0];
    let datagrams_and_wt = [0x33, 1, 0xa0, 0xb8, 0x93, 0x3b, 1];
    for (init, extensions) in [
        (H3Frame::encode_http3_control_stream_init(), vec![]),
        (
            H3Frame::encode_client_control_stream_init(),
            datagrams_and_wt.to_vec(),
        ),
        (
            H3Frame::encode_control_stream_init(),
            [&[8, 1][..], &datagrams_and_wt].concat(),
        ),
    ] {
        let size = (common.len() + extensions.len()) as u8;
        assert_eq!(
            &init[..],
            [&[0, 4, size][..], &common, &extensions].concat()
        );
        let record = init.slice(1..);
        let decoded = H3Frame::decode_exact(record.clone()).unwrap();
        assert_eq!(decoded.encode_to_bytes().unwrap(), record);
        assert_eq!(
            H3Frame::inspect_bytes(record.clone()).parsed.unwrap(),
            decoded
        );
        for i in 0..record.len() {
            let mut partial = BytesMut::from(&record[..i]);
            assert!(H3Frame::try_decode(&mut partial).unwrap().is_none());
            assert_eq!(partial.as_ref(), &record[..i]);
            assert!(H3Frame::inspect_slice(&record[..i]).parsed.is_err());
        }
    }
}

#[test]
fn rejects_bad_settings_and_frame_lengths_before_reserving() {
    for bytes in [
        &[4, 4, 1, 0, 1, 0][..], // duplicate, including non-WT parameters
        &[4, 4, 0x3e, 0, 0x3e, 1],
        &[4, 2, 3, 1], // HTTP/2 only
        &[4, 2, 8, 2],
        &[4, 2, 0x33, 3],
        &[4, 5, 0xa0, 0xb8, 0x93, 0x3b, 2],
        &[4, 1, 1],
        &[7, 2, 0, 0], // GOAWAY with a suffix
    ] {
        assert!(H3Frame::decode_exact(bytes).is_err());
        assert!(H3Frame::inspect_slice(bytes).parsed.is_err());
    }
    let mut huge = BytesMut::from(&[4, 0xc0, 0, 0, 0, 0, 8, 0, 0][..]);
    let capacity = huge.capacity();
    assert!(H3Frame::try_decode_bounded(&mut huge, 64 * 1024).is_err());
    assert_eq!(huge.capacity(), capacity);
}

#[test]
fn extended_connect_roundtrips_only_modern_headers() {
    let headers = request_headers();
    let request = WebTransportConnectRequest::from_headers(&headers).unwrap();
    let wire = request.encode_request().unwrap();
    let inspect = H3Frame::inspect_bytes(wire.clone());
    assert_eq!(inspect.parsed.unwrap(), H3Frame::Headers(headers.clone()));
    for split in 0..=wire.len() {
        let mut partial = BytesMut::from(&wire[..split]);
        if split < wire.len() {
            assert!(H3Frame::try_decode(&mut partial).unwrap().is_none());
            partial.extend_from_slice(&wire[split..]);
        }
        assert_eq!(
            H3Frame::try_decode(&mut partial).unwrap(),
            Some(H3Frame::Headers(headers.clone()))
        );
        assert!(partial.is_empty());
    }
    let accepted = WebTransportConnectRequest::encode_accept_response(Some("moqt-23")).unwrap();
    assert_eq!(
        H3Frame::decode_exact(accepted).unwrap(),
        H3Frame::Headers(vec![
            HeaderField::new(":status", "200"),
            HeaderField::new("wt-protocol", r#""moqt-23""#),
        ])
    );
    assert!(request.encode_request_with_limit(2).is_err());
    assert!(WebTransportConnectRequest::encode_response(200, Some("moqt-23"), 2).is_err());
    assert!(WebTransportConnectRequest::encode_response(403, Some("moqt-23"), 500).is_err());
}

#[test]
fn malformed_connect_pseudo_headers_and_origins_are_never_defaulted() {
    for idx in 0..5 {
        let mut missing = request_headers();
        missing.remove(idx);
        assert!(WebTransportConnectRequest::from_headers(&missing).is_err());
        let mut duplicate = request_headers();
        duplicate.insert(idx, duplicate[idx].clone());
        assert!(WebTransportConnectRequest::from_headers(&duplicate).is_err());
    }
    for (index, value) in [
        (0, "GET"),
        (1, "webtransport"),
        (2, "http"),
        (3, ""),
        (3, "host@private"),
        (3, "example.org:65536"),
        (3, "[::1]suffix"),
        (3, "host/path"),
        (4, ""),
        (4, "moq"),
        (4, "/moq#frag"),
        (4, "/moq%xy"),
        (4, "/with space"),
    ] {
        let mut fields = request_headers();
        fields[index].value = value.into();
        assert!(
            WebTransportConnectRequest::from_headers(&fields).is_err(),
            "{index}"
        );
    }
    for (name, value) in [
        ("origin", "null"),
        ("origin", "https://x/"),
        ("origin", "https://x?y"),
        ("origin", "https://x https://y"),
        ("origin", "https://user@example.org"),
        ("origin", "example.org"),
        ("origin", ""),
        ("Origin", "https://x"),
        ("host", "different.example"),
        (":status", "200"),
        ("upgrade", "webtransport-h3"),
    ] {
        let mut fields = request_headers();
        fields.push(HeaderField::new(name, value));
        assert!(WebTransportConnectRequest::from_headers(&fields).is_err());
    }
    assert!(valid_origin("https://[2001:db8::1]:443"));
    assert!(valid_origin("http://localhost:8080"));
    assert!(valid_path("/x%20y?a=b&c=%2f"));
    assert!(valid_authority("media.example:443"));
}

#[test]
fn structured_protocols_preserve_exact_strings_and_ignore_only_valid_parameters() {
    let line = r#""other,protocol";p="a,b", "moqt-23";flag;v=1.2;t=tok;bin=:YQ==:;date=@5;lang=%"fran%c3%a7ais""#;
    let mut fields = request_headers();
    fields[5].value = line.into();
    fields.push(HeaderField::new("wt-available-protocols", r#""q\"\\uote""#));
    let request = WebTransportConnectRequest::from_headers(&fields).unwrap();
    assert_eq!(
        request.available_protocols,
        ["other,protocol", "moqt-23", "q\"\\uote"]
    );
    let H3Frame::Headers(roundtrip) =
        H3Frame::decode_exact(request.encode_request().unwrap()).unwrap()
    else {
        panic!("missing HEADERS");
    };
    assert_eq!(
        WebTransportConnectRequest::from_headers(&roundtrip).unwrap(),
        request
    );
    let parsed = protocol::Protocols::inspect_text(line);
    assert_eq!(parsed.parsed.unwrap().items, ["other,protocol", "moqt-23"]);
    let choice = parsed.tree.find_by_path("items[1]").unwrap();
    assert_eq!(
        choice.span.start,
        BitPos::from_byte(line.find("\"moqt-23\"").unwrap())
    );
    assert_eq!(
        parsed.tree.node_at_bit(choice.span.start),
        BitHit::Node(choice.id)
    );
    let response = [
        HeaderField::new(":status", "201"),
        HeaderField::new("wt-protocol", r#""moqt-23";ignored=?1"#),
    ];
    assert_eq!(
        WebTransportConnectResponse::from_headers(&response)
            .unwrap()
            .selected_protocol
            .as_deref(),
        Some("moqt-23")
    );
}

#[test]
fn malformed_structured_fields_do_not_salvage_a_recognized_member() {
    for bad in [
        "",
        "moqt-23",
        r#""moqt-23", token"#,
        r#"("moqt-23")"#,
        r#""moqt-23","#,
        r#""moqt-23" "other""#,
        r#""moqt-23";X"#,
        r#""moqt-23";bad="#,
        r#""moqt-23";bad=?9"#,
        r#""moqt-23";bad="unfinished"#,
        r#""moqt-23";bad=:@@:"#,
        r#""moqt-23";bad=%"%ff""#,
        r#""moqt-23", "bad\q""#,
        r#""moqt-23",42"#,
        "\"moqt-23\", \"é\"",
    ] {
        let mut fields = request_headers();
        fields[5].value = bad.into();
        assert!(
            WebTransportConnectRequest::from_headers(&fields).is_err(),
            "{bad}"
        );
        let response = [
            HeaderField::new(":status", "200"),
            HeaderField::new("wt-protocol", bad),
        ];
        assert!(
            WebTransportConnectResponse::from_headers(&response).is_err(),
            "{bad}"
        );
    }
    let choice = HeaderField::new("wt-protocol", r#""moqt-23""#);
    let status = HeaderField::new(":status", "200");
    for invalid in [
        vec![status.clone(), choice.clone(), choice.clone()],
        vec![status.clone(), status.clone(), choice.clone()],
        vec![
            status.clone(),
            HeaderField::new("wt-protocol", r#""moqt-23", "x""#),
        ],
        vec![choice, status],
        vec![HeaderField::new(":status", "0200")],
        vec![HeaderField::new(":status", "101")],
    ] {
        assert!(WebTransportConnectResponse::from_headers(&invalid).is_err());
    }
}

#[test]
fn qpack_cost_is_uncompressed_and_errors_do_not_echo_values() {
    // Each static :status=200 costs 42 bytes although encoded in one.
    let mut block = vec![0, 0];
    block.resize(2 + MAX_FIELD_SECTION_SIZE as usize / 42, 0xd9);
    assert!(qpack::decode_qpack_headers(&mut ByteReader::from_slice(&block)).is_ok());
    block.push(0xd9);
    assert!(matches!(
        qpack::decode_qpack_headers(&mut ByteReader::from_slice(&block)),
        Err(MoqFormatError::FieldLengthExceeded { .. })
    ));
    let private = HeaderField::new(":status", "PRIVATE");
    let error =
        WebTransportConnectResponse::from_headers(std::slice::from_ref(&private)).unwrap_err();
    assert!(!format!("{private:?} {error:?} {error}").contains("PRIVATE"));
}

#[test]
fn webtransport_stream_headers_preserve_nonminimal_varints_and_physical_ranges() {
    for (wire_type, kind) in [
        (0x54, WebTransportStreamKind::Uni),
        (0x41, WebTransportStreamKind::Bi),
    ] {
        // The two-byte type is followed by a four-byte encoding of CONNECT id 4.
        let wire = Bytes::from(vec![0x40, wire_type, 0x80, 0, 0, 4, 0x7b]);
        let (report, suffix) = WebTransportStreamHeader::inspect_prefix(wire.clone());
        let header = report.parsed.unwrap();
        assert_eq!(
            header,
            WebTransportStreamHeader {
                kind,
                session_id: 4
            }
        );
        assert_eq!(&suffix[..], [0x7b]);
        assert_eq!(
            WebTransportStreamHeader::decode_prefix(wire.clone()).unwrap(),
            (header, suffix)
        );
        assert_eq!(
            header.encode_to_bytes().unwrap().as_ref(),
            [0x40, wire_type, 4]
        );
        let id = report.tree.find_by_path("session_id").unwrap();
        assert_eq!(id.span.start, BitPos::from_byte(2));
        assert_eq!(id.span.end, BitPos::from_byte(6));
        assert_eq!(id.value, SyntaxValue::UInt(4));
        assert_eq!(
            report.tree.node_at_bit(BitPos::new(5, 7)),
            BitHit::Node(id.id)
        );
        for split in 0..6 {
            assert!(WebTransportStreamHeader::decode_exact(wire.slice(..split)).is_err());
            let report = WebTransportStreamHeader::inspect_slice(&wire[..split]);
            assert!(report.parsed.is_err());
            let field = if split < 2 { "kind" } else { "session_id" };
            assert_eq!(
                report.tree.find_by_path(field).unwrap().status,
                NodeStatus::Truncated
            );
        }
        assert!(WebTransportStreamHeader::decode_exact(wire).is_err());
    }
    let bad = WebTransportStreamHeader::inspect_slice(&[0x40, 0x41, 3]);
    assert!(bad.parsed.is_err());
    assert_eq!(
        bad.tree.find_by_path("session_id").unwrap().status,
        NodeStatus::Invalid
    );
}

#[test]
fn invalid_stream_associations_are_transactional_and_datagrams_are_bounded() {
    for id in [1, 2, 3, QUIC_VARINT_MAX + 1, u64::MAX] {
        let mut out = BytesMut::from(&b"prefix"[..]);
        assert!(write_wt_uni_header(id, &mut ByteWriter::new(&mut out)).is_err());
        assert!(write_wt_bi_header(id, &mut ByteWriter::new(&mut out)).is_err());
        assert_eq!(&out[..], b"prefix");
        assert!(encode_wt_datagram(id, b"x").is_err());
    }
    let oversized = Bytes::from_static(&[0xd0, 0, 0, 0, 0, 0, 0, 0]);
    assert!(decode_wt_datagram(oversized).is_err());
    for sid in [0, 4, 256, QUIC_VARINT_MAX - 3] {
        let wire = encode_wt_datagram(sid, b"body").unwrap();
        let (decoded_id, payload) = decode_wt_datagram(wire.clone()).unwrap();
        assert_eq!(decoded_id, sid);
        assert_eq!(payload.as_ptr(), wire[wire.len() - 4..].as_ptr());
        assert_eq!(
            WebTransportDatagram::inspect_bytes(wire)
                .parsed
                .unwrap()
                .quarter_stream_id,
            sid / 4
        );
    }
}

#[test]
fn application_reset_mapping_skips_http3_reserved_codes() {
    assert_eq!(wt_stream_error_to_h3(0), 0x52e4_a40f_a8db);
    assert_eq!(wt_stream_error_to_h3(u32::MAX), 0x52e5_ac98_3162);
    for n in [0, 1, 29, 30, 31, 59, 60, 61, u32::MAX - 1, u32::MAX] {
        let mapped = wt_stream_error_to_h3(n);
        assert_ne!((mapped - 0x21) % 0x1f, 0);
        assert_eq!(h3_stream_error_to_wt(mapped), Some(n));
    }
    for invalid in [
        0,
        WT_APPLICATION_ERROR_FIRST - 1,
        WT_APPLICATION_ERROR_FIRST + 30,
        WT_APPLICATION_ERROR_LAST + 1,
        u64::MAX,
    ] {
        assert_eq!(h3_stream_error_to_wt(invalid), None);
    }
}
