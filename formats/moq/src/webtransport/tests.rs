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
    let browser = [
        8, 1, 0x33, 1, 0xab, 0x60, 0x37, 0x42, 1, 0xc0, 0, 0, 0, 0xc6, 0x71, 0x70, 0x6a, 1,
    ];
    for (init, extensions) in [
        (H3Frame::encode_http3_control_stream_init(), vec![]),
        (
            H3Frame::encode_client_control_stream_init(),
            datagrams_and_wt.to_vec(),
        ),
        (
            H3Frame::encode_server_control_stream_init(true),
            [&browser[..], &datagrams_and_wt[2..]].concat(),
        ),
        (
            H3Frame::encode_server_control_stream_init(false),
            browser.to_vec(),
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
        &[4, 5, 0xab, 0x60, 0x37, 0x42, 2],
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
    let request =
        WebTransportConnectRequest::from_headers(&headers, WebTransportVersion::Draft17).unwrap();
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
    let accepted = WebTransportConnectResponse::encode(
        200,
        Some("moqt-23"),
        MAX_FIELD_SECTION_SIZE,
        WebTransportVersion::Draft17,
    )
    .unwrap();
    assert_eq!(
        H3Frame::decode_exact(accepted).unwrap(),
        H3Frame::Headers(vec![
            HeaderField::new(":status", "200"),
            HeaderField::new("wt-protocol", r#""moqt-23""#),
        ])
    );
    assert!(request.encode_request_with_limit(2).is_err());
    assert!(
        WebTransportConnectResponse::encode(200, Some("moqt-23"), 2, WebTransportVersion::Draft17)
            .is_err()
    );
    assert!(
        WebTransportConnectResponse::encode(
            403,
            Some("moqt-23"),
            500,
            WebTransportVersion::Draft17
        )
        .is_err()
    );
}

#[test]
fn browser_connect_binds_upgrade_and_draft_marker_to_peer_settings() {
    use WebTransportVersion::*;
    let mut headers = request_headers();
    headers[1].value = "webtransport".into();
    headers.push(HeaderField::new("origin", "http://127.0.0.1:8000"));
    let marker = HeaderField::new("sec-webtransport-http3-draft02", "1");
    let parse = WebTransportConnectRequest::from_headers;

    assert!(parse(&headers, Draft02).is_err());
    assert!(parse(&headers, Draft07).is_ok());
    assert!(parse(&headers, Draft17).is_err());
    headers.push(marker.clone());
    for version in [Draft02, Draft07] {
        let request = parse(&headers, version).unwrap();
        assert_eq!(request.available_protocols, ["moqt-23"]);
        for (name, value) in [
            ("origin", "null"),
            ("sec-webtransport-http3-draft02", "0"),
            ("sec-webtransport-http3-draft02", "01"),
            ("wt-available-protocols", "moqt-23"),
        ] {
            let mut invalid = headers.clone();
            invalid.iter_mut().find(|h| h.name == name).unwrap().value = value.into();
            assert!(parse(&invalid, version).is_err());
        }
        let mut missing = headers.clone();
        missing.retain(|h| h.name != "origin");
        assert!(parse(&missing, version).is_err());
        for field in [
            marker.clone(),
            HeaderField::new("sec-webtransport-http3-draft", "draft02"),
        ] {
            let mut invalid = headers.clone();
            invalid.push(field);
            assert!(parse(&invalid, version).is_err());
        }
    }
    headers[1].value = "webtransport-h3".into();
    for version in [Draft02, Draft07, Draft17] {
        assert!(parse(&headers, version).is_err());
    }
}

#[test]
fn only_successful_draft02_responses_select_the_legacy_wire_version() {
    use WebTransportVersion::*;
    let encode = WebTransportConnectResponse::encode;
    let status = HeaderField::new(":status", "200");
    let protocol = HeaderField::new("wt-protocol", r#""moqt-23""#);
    let marker = HeaderField::new("sec-webtransport-http3-draft", "draft02");
    for version in [Draft02, Draft07, Draft17] {
        let bytes = encode(200, Some("moqt-23"), MAX_FIELD_SECTION_SIZE, version).unwrap();
        let mut expected = vec![status.clone(), protocol.clone()];
        if version == Draft02 {
            expected.push(marker.clone());
        }
        assert_eq!(
            H3Frame::decode_exact(bytes).unwrap(),
            H3Frame::Headers(expected)
        );
        let rejected = encode(403, None, MAX_FIELD_SECTION_SIZE, version).unwrap();
        assert_eq!(
            H3Frame::decode_exact(rejected).unwrap(),
            H3Frame::Headers(vec![HeaderField::new(":status", "403")])
        );
    }
    // RFC 9114 §4.2.2 counts 32 bytes per field in addition to its name and value.
    let limit = [&status, &protocol, &marker]
        .map(|field| (32 + field.name.len() + field.value.len()) as u64)
        .into_iter()
        .sum::<u64>();
    assert!(encode(200, Some("moqt-23"), limit, Draft02).is_ok());
    assert!(encode(200, Some("moqt-23"), limit - 1, Draft02).is_err());
}

#[test]
fn malformed_connect_pseudo_headers_and_origins_are_never_defaulted() {
    for idx in 0..5 {
        let mut missing = request_headers();
        missing.remove(idx);
        assert!(
            WebTransportConnectRequest::from_headers(&missing, WebTransportVersion::Draft17)
                .is_err()
        );
        let mut duplicate = request_headers();
        duplicate.insert(idx, duplicate[idx].clone());
        assert!(
            WebTransportConnectRequest::from_headers(&duplicate, WebTransportVersion::Draft17)
                .is_err()
        );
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
            WebTransportConnectRequest::from_headers(&fields, WebTransportVersion::Draft17)
                .is_err(),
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
        assert!(
            WebTransportConnectRequest::from_headers(&fields, WebTransportVersion::Draft17)
                .is_err()
        );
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
    let request =
        WebTransportConnectRequest::from_headers(&fields, WebTransportVersion::Draft17).unwrap();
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
        WebTransportConnectRequest::from_headers(&roundtrip, WebTransportVersion::Draft17).unwrap(),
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
            WebTransportConnectRequest::from_headers(&fields, WebTransportVersion::Draft17)
                .is_err(),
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
fn qpack_static_index_selects_only_the_referenced_parts_of_the_field_line() {
    use wire_codec::{BitSpan, RefRole, ValueKey};

    // Static index 17 supplies ":method: GET" for an indexed line, but
    // only ":method" before the literal POST in a name reference.
    let literal = &[1, 9, 0, 0, 0x5f, 2, 4, b'P', b'O', b'S', b'T'][..];
    let indexed = &[1, 3, 0, 0, 0xd1][..];
    for (raw, method, summary, syntax, excluded) in [
        (literal, "POST", None, "4.5.4", "4.5.2"),
        (indexed, "GET", Some("GET"), "4.5.2", "4.5.4"),
    ] {
        let frame = H3Frame::decode_exact(raw).unwrap();
        let report = H3Frame::inspect_slice(raw);
        assert_eq!(report.parsed.unwrap(), frame);
        assert_eq!(
            frame,
            H3Frame::Headers(vec![HeaderField::new(":method", method)])
        );
        let resolved = report
            .tree
            .find_by_path("field_line[0].resolved_index")
            .unwrap();
        assert_eq!(resolved.span.wire_bits(), 0);
        assert_eq!(resolved.value, SyntaxValue::UInt(17));
        let row = resolved.value_info().unwrap();
        assert_eq!(row.key, ValueKey::Exact(17));
        assert_eq!(row.label, ":method");
        assert_eq!(row.summary, summary);
        assert!(resolved.semantics().refs().any(|r| {
            r.spec == &media_standards::RFC9204
                && r.role == RefRole::ValueTable
                && r.clause == Some("A")
        }));
        for node in report
            .tree
            .nodes
            .iter()
            .filter(|n| matches!(n.name(), "static_table" | "index" | "resolved_index"))
        {
            assert!(
                node.semantics().refs().any(|r| {
                    r.spec == &media_standards::RFC9204
                        && r.role == RefRole::Syntax
                        && r.clause == Some(syntax)
                }),
                "{}",
                report.tree.node_path(node.id)
            );
            assert!(!node.semantics().refs().any(|r| r.clause == Some(excluded)));
        }
        let prefix = report
            .tree
            .find_by_path("field_line[0].qpack_field_prefix.index")
            .unwrap();
        assert!(prefix.value_info().is_none());
        assert_eq!(
            report.tree.node_at_bit(prefix.span.start),
            BitHit::Node(prefix.id)
        );
        if method == "POST" {
            assert_eq!(prefix.value, SyntaxValue::UInt(15));
            let continuation = report.tree.find_by_path("field_line[0].index").unwrap();
            assert_eq!(continuation.span, BitSpan::from_byte_range(5, 6));
            assert_eq!(continuation.value, SyntaxValue::UInt(2));
            assert!(continuation.value_info().is_none());
            let value = report.tree.find_by_path("field_line[0].value").unwrap();
            assert_eq!(&raw[value.span.byte_range()], b"POST");
        } else {
            assert_eq!(prefix.value, SyntaxValue::UInt(17));
            assert!(report.tree.find_by_path("field_line[0].value").is_none());
        }
    }
    for raw in [
        &[1, 3, 0, 0, 0x5f][..],   // name index continuation missing
        &[1, 3, 0, 0, 0xff],       // indexed line continuation missing
        &[1, 4, 0, 0, 0x5f, 0x54], // name index 99
        &[1, 4, 0, 0, 0xff, 0x24], // field line index 99
    ] {
        let report = H3Frame::inspect_slice(raw);
        let plain = H3Frame::decode_exact(raw).unwrap_err();
        assert_eq!(
            std::mem::discriminant(&report.parsed.unwrap_err()),
            std::mem::discriminant(&plain)
        );
        assert!(
            report
                .tree
                .find_by_path("field_line[0].resolved_index")
                .is_none()
        );
    }
}

#[test]
fn browser_connect_decodes_static_references_and_huffman_fields() {
    // Independent pylsqpack 1.2.1, dynamic capacity zero. The Origin name uses
    // static index 90, both the protocol list name and value use HPACK Huffman.
    const WIRE: &[u8] = &[
        0x01, 0x40, 0x6e, 0x00, 0x00, 0xd7, 0xcf, 0x50, 0x8a, 0x08, 0x9d, 0x5c, 0x0b, 0x81, 0x70,
        0xdc, 0x69, 0xa6, 0x99, 0x51, 0x83, 0x62, 0x93, 0xf6, 0x2f, 0x00, 0xb9, 0x5d, 0x87, 0x49,
        0xc8, 0x7a, 0x3f, 0x89, 0xf0, 0x58, 0xd3, 0x60, 0xea, 0x45, 0x67, 0xb1, 0x3f, 0x2f, 0x0e,
        0x41, 0x48, 0xb7, 0x82, 0xc6, 0x9b, 0x07, 0x52, 0x2b, 0x3d, 0x89, 0x5a, 0x74, 0xa6, 0xb6,
        0x56, 0x92, 0xc1, 0xca, 0x90, 0x0b, 0x01, 0x31, 0x5f, 0x4b, 0x8f, 0x9d, 0x29, 0xae, 0xe3,
        0x0c, 0x04, 0x4e, 0xae, 0x05, 0xc0, 0xb8, 0x6e, 0x3c, 0x00, 0x03, 0x2f, 0x09, 0xf0, 0x95,
        0x87, 0xdc, 0x66, 0xa0, 0x71, 0xd0, 0x55, 0xab, 0xb0, 0xe9, 0x39, 0x0f, 0x42, 0x3f, 0x88,
        0xfe, 0x69, 0x3f, 0x64, 0xac, 0x26, 0x7f, 0x9f,
    ];
    let frame = H3Frame::decode_exact(WIRE).unwrap();
    let report = H3Frame::inspect_slice(WIRE);
    assert_eq!(report.parsed.unwrap(), frame);
    let H3Frame::Headers(headers) = &frame else {
        panic!("missing CONNECT headers");
    };
    assert_eq!(
        headers[6],
        HeaderField::new("origin", "http://127.0.0.1:8000")
    );
    let resolved = report
        .tree
        .find_by_path("field_line[6].resolved_index")
        .unwrap();
    assert_eq!(resolved.span.wire_bits(), 0);
    assert_eq!(resolved.value, SyntaxValue::UInt(90));
    assert_eq!(resolved.value_info().unwrap().label, "origin");
    let table = resolved.desc.semantics.values.unwrap();
    assert_eq!(table.entries().len(), 99);
    assert!(table.entries().iter().all(|row| row.summary.is_none()));
    let indexed = report
        .tree
        .find_by_path("field_line[1].resolved_index")
        .unwrap();
    let lines = indexed.desc.semantics.values.unwrap();
    assert_eq!(lines.lookup(15).unwrap().summary, Some("CONNECT"));
    assert_eq!(lines.lookup(98).unwrap().summary, Some("sameorigin"));
    assert!(lines.lookup(99).is_none() && table.lookup(99).is_none());
    for row in lines.entries() {
        let wire_codec::ValueKey::Exact(index) = row.key else {
            panic!()
        };
        assert_eq!(table.lookup(index).unwrap().label, row.label);
    }
    for fragment in report.tree.nodes.iter().filter(|n| n.name() == "index") {
        assert!(fragment.value_info().is_none());
    }
    let request =
        WebTransportConnectRequest::from_headers(headers, WebTransportVersion::Draft02).unwrap();
    assert_eq!(request.path, "/moq");
    assert_eq!(request.authority, "127.0.0.1:4443");
    assert_eq!(request.available_protocols, ["moqt-23"]);
    for (path, start, end) in [
        ("field_line[6].value", 71, 86),
        ("field_line[7].name", 88, 104),
        ("field_line[7].value", 105, 113),
    ] {
        let node = report.tree.find_by_path(path).unwrap();
        assert_eq!(node.span, wire_codec::BitSpan::from_byte_range(start, end));
        assert_eq!(
            report.tree.node_at_bit(node.span.start),
            BitHit::Node(node.id)
        );
    }
    for split in 0..WIRE.len() {
        let mut partial = BytesMut::from(&WIRE[..split]);
        assert!(H3Frame::try_decode(&mut partial).unwrap().is_none());
        assert_eq!(partial.as_ref(), &WIRE[..split]);
        assert!(H3Frame::inspect_slice(&WIRE[..split]).parsed.is_err());
        partial.extend_from_slice(&WIRE[split..]);
        assert_eq!(
            H3Frame::try_decode(&mut partial).unwrap().as_ref(),
            Some(&frame)
        );
    }
    let mut bad_padding = WIRE.to_vec();
    *bad_padding.last_mut().unwrap() &= !1;
    let invalid = H3Frame::inspect_slice(&bad_padding);
    assert!(H3Frame::decode_exact(bad_padding.as_slice()).is_err());
    assert!(invalid.parsed.is_err());
    let value = invalid.tree.find_by_path("field_line[7].value").unwrap();
    assert_eq!(value.status, NodeStatus::Invalid);
    assert_eq!(value.span, wire_codec::BitSpan::from_byte_range(105, 113));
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
            report
                .tree
                .find_by_path("kind")
                .unwrap()
                .value_info()
                .unwrap()
                .key,
            wire_codec::ValueKey::Exact(wire_type.into())
        );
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

#[test]
fn close_session_inspection_uses_the_original_bytes_and_checks_utf8() {
    // Non-minimal type and length. The application code is a big-endian u32.
    let wire = Bytes::from_static(&[
        0x80, 0, 0x28, 0x43, 0x40, 6, 0x12, 0x34, 0x56, 0x78, b'o', b'k',
    ]);
    let report = WebTransportClose::inspect_slice(&wire);
    let close = WebTransportClose::decode_exact(wire.clone()).unwrap();
    assert_eq!(report.parsed.unwrap(), close);
    assert_eq!(close, WebTransportClose::new(0x12345678, "ok"));
    assert_eq!(
        &close.encode_to_bytes().unwrap()[..],
        [0x68, 0x43, 6, 0x12, 0x34, 0x56, 0x78, b'o', b'k']
    );
    for (field, start, end) in [
        ("capsule_type", 0, 4),
        ("length", 4, 6),
        ("code", 6, 10),
        ("reason", 10, 12),
    ] {
        let node = report.tree.find_by_path(field).unwrap();
        assert_eq!(node.span.start, BitPos::from_byte(start));
        assert_eq!(node.span.end, BitPos::from_byte(end));
        assert_eq!(
            report.tree.node_at_bit(node.span.start),
            BitHit::Node(node.id)
        );
        for split in start..end {
            assert!(WebTransportClose::decode_exact(wire.slice(..split)).is_err());
            let truncated = WebTransportClose::inspect_slice(&wire[..split]);
            assert!(truncated.parsed.is_err());
            assert_eq!(
                truncated.tree.find_by_path(field).unwrap().status,
                NodeStatus::Truncated
            );
        }
    }
    for (bad, field) in [
        (&[0x68, 0x44, 4, 0, 0, 0, 0][..], "capsule_type"),
        (&[0x68, 0x43, 0x44, 5], "length"),
        (&[0x68, 0x43, 3, 0, 0, 0], "length"),
        (&[0x68, 0x43, 5, 0, 0, 0, 0, 0xff], "reason"),
    ] {
        assert!(WebTransportClose::decode_exact(bad).is_err());
        let report = WebTransportClose::inspect_slice(bad);
        assert!(report.parsed.is_err());
        assert_eq!(
            report.tree.find_by_path(field).unwrap().status,
            NodeStatus::Invalid
        );
    }
}

#[test]
fn close_session_reason_limit_applies_before_writing() {
    for (prefix, expected_len) in [(1021, 1024), (1022, 1022), (1023, 1023)] {
        let reason = format!("{}终PRIVATE", "a".repeat(prefix));
        let close = WebTransportClose::new(u32::MAX, &reason);
        assert_eq!(close.reason.len(), expected_len);
        assert_eq!(
            WebTransportClose::decode_exact(close.encode_to_bytes().unwrap()).unwrap(),
            close
        );
        let invalid = WebTransportClose { code: 0, reason };
        assert!(!format!("{invalid:?}").contains("PRIVATE"));
        let mut bytes = BytesMut::from(&b"prefix"[..]);
        assert!(invalid.encode(&mut ByteWriter::new(&mut bytes)).is_err());
        assert_eq!(&bytes[..], b"prefix");
    }
}

#[test]
fn close_session_skips_unknown_capsules_without_buffering_their_values() {
    let mut decoder = WebTransportCapsules::default();
    // A zero-length capsule, then 65536 bytes containing fake close headers.
    assert_eq!(
        decoder.receive(&[0x21, 0, 0x22, 0x80, 1, 0, 0]).unwrap(),
        None
    );
    assert!(decoder.finish().is_err());
    for _ in 0..8192 {
        assert_eq!(
            decoder.receive(&[0x68, 0x43, 4, 0, 0, 0, 0, 0]).unwrap(),
            None
        );
    }
    decoder.finish().unwrap();
    for b in [0x68, 0x43, 4, 0, 0, 0] {
        assert_eq!(decoder.receive(&[b]).unwrap(), None);
        assert!(decoder.finish().is_err());
    }
    assert_eq!(
        decoder.receive(&[13]).unwrap(),
        Some(WebTransportClose::new(13, ""))
    );
    decoder.finish().unwrap();
    assert!(decoder.receive(&[0]).is_err());
}
