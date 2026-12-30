#[cfg(test)]
mod tests {
    use crate::*;
    use crate::{
        EntityAnchor, PayloadKind, SessionOrigin, TransportEvent, TransportId, WireRecord, demo,
        inspect_lineage_node,
    };
    use tokio_util::bytes::Bytes;
    use wire_codec::*;
    use wire_codec::{BitHit, BitPos};

    fn view(kind: HttpPartKind, wire: &'static [u8]) -> InspectView {
        let session =
            crate::Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
        let backing = ByteBacking::Transport {
            transport_id: TransportId(0),
            kind: kind.wire(),
            bytes: Bytes::from_static(wire),
        };
        let view = super::super::inspect_target_bytes(
            &session,
            kind.wire().target,
            kind.wire().label,
            backing,
            None,
        )
        .unwrap();
        assert_eq!(view.target, kind.wire().target);
        assert_eq!(view.raw_bytes.as_ref(), wire);
        assert_eq!(view.tree.root().unwrap().span.byte_range(), 0..wire.len());
        // All bytes, including separators and the unparsed suffix on error, must
        // have exactly one terminal field with matching reverse lookup.
        let mut next = 0;
        for node in view
            .tree
            .nodes
            .iter()
            .filter(|node| node.coding != BitCoding::Group)
        {
            let span = node.span.byte_range();
            assert_eq!(span.start, next);
            next = span.end;
            for offset in span {
                assert_eq!(
                    view.tree.node_at_bit(BitPos::from_byte(offset)),
                    BitHit::Node(node.id)
                );
            }
        }
        assert_eq!(next, wire.len());
        view
    }

    fn field<'a>(v: &'a InspectView, path: &str) -> &'a [u8] {
        let field = v
            .tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("missing {path}"));
        &v.raw_bytes[field.span.byte_range()]
    }

    #[test]
    fn http_dispatch_also_works_on_source_bytes_without_a_transport_event() {
        let session =
            crate::Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
        let target = HttpPartKind::Body.wire().target;
        let v = super::super::inspect_target_bytes(
            &session,
            target,
            "Body",
            crate::ByteBacking::StreamSlice {
                outer_range: 0..3,
                layer_range: 0..3,
            },
            None,
        )
        .unwrap();
        assert_eq!(v.target, target);
        assert_eq!(field(&v, "body"), b"FLV");
        assert_eq!(
            v.transport_payload(),
            Some(v.tree.find_by_path("body").unwrap().id)
        );
        assert_eq!(v.payload_kind, PayloadKind::Binary);
    }

    #[test]
    fn request_preserves_target_duplicate_headers_separators_and_whitespace() {
        let v = view(HttpPartKind::Request, b"GET /stream?token=abc HTTP/1.1\r\nAuthorization:\t Basic eA== \t\r\nX-Tag: one:two\r\nX-Tag:\r\n\r\n");
        assert_eq!(v.payload_kind, PayloadKind::TextUtf8);
        assert_eq!(v.error_message, None);
        assert_eq!(field(&v, "request_line.method"), b"GET");
        let method = v.tree.find_by_path("request_line.method").unwrap();
        assert_eq!(method.value_info().unwrap().label, "GET");
        let methods = method.desc.semantics.values.unwrap();
        assert_eq!(
            methods.lookup_text("*").unwrap().status,
            ValueStatus::Reserved
        );
        let version = v.tree.find_by_path("request_line.version").unwrap();
        assert_eq!(version.value_info().unwrap().label, "HTTP/1.1");
        assert!(
            version
                .desc
                .semantics
                .values
                .unwrap()
                .lookup_text("HTTP/1.0")
                .is_some()
        );
        assert_eq!(field(&v, "request_line.target"), b"/stream?token=abc");
        assert_eq!(field(&v, "request_line.version"), b"HTTP/1.1");
        assert_eq!(field(&v, "request_line.space[1]"), b" ");
        assert_eq!(field(&v, "request_line.crlf"), b"\r\n");
        assert_eq!(field(&v, "header[0].name"), b"Authorization");
        assert_eq!(field(&v, "header[0].colon"), b":");
        assert_eq!(field(&v, "header[0].whitespace"), b"\t ");
        assert_eq!(field(&v, "header[0].value"), b"Basic eA==");
        assert_eq!(field(&v, "header[1].value"), b"one:two");
        assert_eq!(field(&v, "header[2].value"), b"");
        assert_eq!(field(&v, "headers_end"), b"\r\n");
    }

    #[test]
    fn unregistered_start_line_values_keep_their_original_tokens() {
        let request = view(HttpPartKind::Request, b"get / HTTP/1.8\r\n\r\n");
        assert_eq!(request.error_message, None);
        for (field, token) in [("method", "get"), ("version", "HTTP/1.8")] {
            let node = request.tree.find_by_path(field).unwrap();
            assert_eq!(node.value, SyntaxValue::Text(token.into()));
            assert!(node.value_info().is_none());
        }
        let response = view(HttpPartKind::Response, b"HTTP/1.1 599 OK\r\n\r\n");
        assert_eq!(response.error_message, None);
        let status = response.tree.find_by_path("status_code").unwrap();
        assert_eq!(status.value, SyntaxValue::UInt(599));
        assert!(status.value_info().is_none());
    }

    #[test]
    fn response_keeps_optional_reason_and_opaque_field_values() {
        let v = view(
            HttpPartKind::Response,
            b"HTTP/1.1  206 Partial Content\r\nX-Bin:\xff\r\n\r\n",
        );
        assert_eq!(v.error_message, None);
        assert_eq!(v.payload_kind, PayloadKind::Binary);
        assert_eq!(field(&v, "status_line.space[0]"), b"  ");
        let status = v.tree.find_by_path("status_line.status_code").unwrap();
        assert_eq!(status.value_info().unwrap().label, "Partial Content");
        let codes = status.desc.semantics.values.unwrap();
        assert_eq!(codes.lookup(305).unwrap().status, ValueStatus::Deprecated);
        for reserved in [306, 402, 418] {
            assert_eq!(
                codes.lookup(reserved).unwrap().status,
                ValueStatus::Reserved
            );
        }
        assert_eq!(field(&v, "status_line.reason_phrase"), b"Partial Content");
        assert_eq!(
            v.tree.find_by_path("status_code").unwrap().value,
            SyntaxValue::UInt(206)
        );
        assert_eq!(field(&v, "header[0].value"), b"\xff");
        assert!(matches!(
            v.tree.find_by_path("header[0].value").unwrap().value,
            SyntaxValue::BytesRange { .. }
        ));
        let bare = view(
            HttpPartKind::Response,
            b"HTTP/1.1 200\r\nX-Test : ok\r\n\r\n",
        );
        assert_eq!(bare.error_message, None);
        assert!(bare.tree.find_by_path("reason_phrase").is_none());
        assert_eq!(field(&bare, "header[0].value"), b"ok");
    }

    #[test]
    fn chunk_extensions_binary_bodies_and_trailers_have_distinct_spans() {
        let data = view(
            HttpPartKind::Chunk,
            b"00a ; a = \"x;\\\"y\";flag;z=1\r\n\0\xff\r\n123456\r\n",
        );
        assert_eq!(data.error_message, None);
        assert_eq!(data.payload_kind, PayloadKind::Binary);
        assert_eq!(field(&data, "chunk_size"), b"00a");
        let size = data.tree.find_by_path("chunk_size").unwrap().semantics();
        assert!(
            size.refs()
                .any(|r| r.spec == &media_standards::RFC9112 && r.clause == Some("7.1"))
        );
        assert_eq!(
            size.field.semantics.quantity,
            Some(FieldQuantity::PayloadBytes)
        );
        assert_eq!(
            data.tree.find_by_path("chunk_size").unwrap().value,
            SyntaxValue::UInt(10)
        );
        assert_eq!(field(&data, "extension[0].value"), b"\"x;\\\"y\"");
        assert_eq!(field(&data, "extension[1].name"), b"flag");
        assert_eq!(field(&data, "extension[2].value"), b"1");
        assert_eq!(field(&data, "crlf"), b"\r\n");
        assert_eq!(field(&data, "chunk_data"), b"\0\xff\r\n123456");
        assert_eq!(field(&data, "chunk_delimiter"), b"\r\n");
        let last = view(HttpPartKind::Chunk, b"0;done\r\nX-Sum: 1a\r\n\r\n");
        assert_eq!(last.error_message, None);
        assert_eq!(last.transport_payload(), None);
        assert_eq!(
            last.tree.find_by_path("chunk_size").unwrap().value,
            SyntaxValue::UInt(0)
        );
        assert_eq!(field(&last, "extension[0].name"), b"done");
        assert_eq!(field(&last, "trailer[0].value"), b"1a");
        assert_eq!(field(&last, "trailers_end"), b"\r\n");
        assert!(last.tree.find_by_path("chunk_data").is_none());
        let empty = view(HttpPartKind::Chunk, b"0\r\n\r\n");
        assert_eq!(empty.error_message, None);
        assert_eq!(field(&empty, "trailers_end"), b"\r\n");
        assert_eq!(empty.payload_kind, PayloadKind::Binary);
        let plain = view(HttpPartKind::Body, b"FLV");
        assert_eq!(field(&plain, "body"), b"FLV");
        assert_eq!(plain.payload_kind, PayloadKind::Binary);
        assert_eq!(
            plain.transport_payload(),
            Some(plain.tree.find_by_path("body").unwrap().id)
        );
    }

    #[test]
    fn interleaved_chunk_parts_reuse_http_fields_without_inventing_missing_bytes() {
        use HttpPartKind::{ChunkData, ChunkDelimiter, ChunkSize, Trailers};
        let size = view(ChunkSize, b"8;flag\r\n");
        assert_eq!(size.error_message, None);
        assert_eq!(field(&size, "chunk_size"), b"8");
        assert_eq!(field(&size, "extension[0].name"), b"flag");
        assert_eq!(size.transport_payload(), None);
        let data = view(ChunkData, b"ab\r\n");
        assert_eq!(field(&data, "chunk_data"), b"ab\r\n");
        assert_eq!(
            data.transport_payload(),
            Some(data.tree.find_by_path("chunk_data").unwrap().id)
        );
        let delimiter = view(ChunkDelimiter, b"\r\n");
        assert_eq!(field(&delimiter, "chunk_delimiter"), b"\r\n");
        assert_eq!(delimiter.transport_payload(), None);
        let trailers = view(Trailers, b"X-Sum: 1a\r\n\r\n");
        assert_eq!(field(&trailers, "trailer[0].value"), b"1a");
        assert_eq!(trailers.transport_payload(), None);
        assert!(view(ChunkSize, b"8\r\nbody").error_message.is_some());
        assert!(view(ChunkDelimiter, b"\r").error_message.is_some());
        assert!(view(Trailers, b"X-Sum: 1a\r\n").error_message.is_some());
    }

    #[test]
    fn plain_body_uses_global_ids_and_only_expands_tags_matching_the_source() {
        let raw = demo::build_demo_flv_bytes();
        let mut session = crate::Inputs::from_bytes("demo.flv", raw.clone(), None)
            .unwrap()
            .with_origin(SessionOrigin::Reconstructed);
        let first = session.packets[1].byte_range.clone();
        let second = session.packets[2].byte_range.clone();
        let last = session.packets[3].byte_range.clone();
        let start = first.end - 3;
        let mut bytes = raw[start..last.end].to_vec();
        // Simulate a discarded tag shifting the mapping of a later video tag.
        bytes[last.start - start] ^= 1;
        let id = TransportId(0);
        session.transport.push(TransportEvent {
            id,
            index: 0,
            timestamp_us: 0,
            direction: "Rx".into(),
            protocol: "HTTP".into(),
            summary: "Body".into(),
            byte_range: 0..0,
            // The captured record's kind takes precedence over stale metadata.
            inspect_target: HttpPartKind::Request.wire().target,
            wire: Some(WireRecord {
                kind: HttpPartKind::Body.wire(),
                chunk_number: None,
                data_range: 0..bytes.len(),
                media: vec![crate::WireMediaMapping {
                    wire_start: 0,
                    source: start..last.end,
                }],
                bytes: bytes.into(),
            }),
        });
        let lineage = session.resolve_lineage(EntityAnchor::Transport(id));
        assert_eq!(
            lineage.active_node().unwrap().target,
            HttpPartKind::Body.wire().target
        );
        let mut v = inspect_lineage_node(&session, lineage.active_node().unwrap()).unwrap();
        assert_eq!(v.target, HttpPartKind::Body.wire().target);
        assert_eq!(v.payload_kind, PayloadKind::Binary);
        let payload = v.transport_payload().unwrap();
        assert!(!v.tree.find_by_path("body").unwrap().is_opaque());
        let tail = v.tree.find_by_path("body.packet[1]").unwrap();
        assert_eq!(tail.span.byte_range(), 0..3);
        // Packet placement is a projection of the recording index.
        assert!(tail.semantics().field.semantics.summary.is_some());
        assert_eq!(tail.semantics().refs().count(), 0);
        assert_eq!(v.transport_packet(tail.id), Some((PacketId(1), false)));
        let full = v.tree.find_by_path("body.packet[2]").unwrap();
        assert_eq!(full.meaning.as_deref(), Some("FLV-Audio"));
        assert_eq!(
            full.span.byte_range(),
            second.start - start..second.end - start
        );
        let full = full.id;
        assert_eq!(v.transport_packet(full), Some((PacketId(2), true)));
        assert!(v.tree.find_by_path("packet[3]").is_none());
        assert!(
            session
                .transport_packet_at(id, last.start - start)
                .is_none()
        );
        assert_eq!(
            v.tree.node_at_bit(BitPos::from_byte(last.start - start)),
            BitHit::Node(payload)
        );
        assert!(v.expand_transport_packet(&session, full));
        assert_eq!(v.transport_payload(), Some(payload));
        let tag_type = v
            .tree
            .find_by_path("body.packet[2].flv_tag.tag_header.tag_flags.tag_type")
            .unwrap();
        assert_eq!(tag_type.value, SyntaxValue::UInt(8));
        assert_eq!(tag_type.span.start.byte as usize, second.start - start);
        assert_eq!(
            v.tree.node_at_bit(tag_type.span.start),
            BitHit::Node(tag_type.id)
        );
        assert!(v.tree.find_by_path("audio_object_type").is_some());
    }

    #[test]
    fn partial_chunk_keeps_data_and_reports_which_field_was_cut_short() {
        for (raw, expected_data, missing) in [
            (
                b"7\r\nFLV\r\n".as_slice(),
                b"FLV\r\n".as_slice(),
                "chunk_data",
            ),
            (b"3\r\nFLV", b"FLV", "chunk_delimiter"),
            (b"3\r\nFLV\r", b"FLV", "chunk_delimiter"),
        ] {
            let v = view(HttpPartKind::Chunk, raw);
            assert!(v.error_message.is_some());
            assert_eq!(field(&v, "chunk_data"), expected_data);
            let truncated = v.tree.find_by_path(missing).unwrap();
            assert_eq!(truncated.status, NodeStatus::Truncated);
            assert!(v.tree.diagnostics.iter().any(|d| d.node_id == truncated.id));
        }
    }

    #[test]
    fn malformed_or_truncated_parts_keep_the_original_bytes_and_report_failure() {
        use HttpPartKind::*;
        for (kind, raw) in [
            (Request, b"GET / HTTP/1.1\r\nBad\r\n\r\n".as_slice()),
            (Response, b"HTTP/1.1 200 OK\r\n"),
            (Chunk, b"10000000000000000\r\n"),
            (Chunk, b"2;key=\"unterminated\r\n"),
            (Chunk, b"2\r\nab\n\n"),
            (Chunk, b"0\r\n"),
            (Chunk, b"0\r\nX-Foo: 1\r\n"),
            (Chunk, b"0\r\n\r\nextra"),
            (Chunk, b"2\r\nab\r\nextra"),
        ] {
            let v = view(kind, raw);
            assert!(v.error_message.is_some());
            assert!(!v.tree.diagnostics.is_empty());
        }
    }
}
