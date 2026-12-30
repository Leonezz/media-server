//! RFC 3261 SIP, GB/T 28181 SDP/MANSCDP+XML/PTZ, and GB 35114 header formats.

pub mod errors;
pub mod id;
pub mod manscdp;
pub mod message;
pub mod ptz;
pub mod sdp;

pub use errors::{SipFormatError, SipFormatResult};
pub use id::{GbDeviceId, SipUri};
pub use manscdp::{CatalogItem, MANSCDP_MAX_DEPTH, ManscdpMessage};
pub use message::{
    MAX_SIP_CONTENT_LENGTH, MAX_SIP_HEADER_BYTES, MAX_SIP_HEADERS, SipAddress, SipAuthHeader,
    SipCSeq, SipFrameStatus, SipHeader, SipKeepAlive, SipMessage, SipMethod, SipStartLine, SipVia,
    extract_sip_frame,
};
pub use ptz::{GbPtzAction, GbPtzCommand, PTZ_CMD_LEN, PTZ_SYNC_BYTE, ptz_checksum};
pub use sdp::{Gb28181Sdp, GbMediaTransport};

#[cfg(test)]
mod tests {
    use super::*;
    use wire_codec::TextInspect;

    #[test]
    fn sip_message_roundtrip_inspect_and_secret_redaction() {
        let raw = concat!(
            "REGISTER sip:34020000002000000001@127.0.0.1:5060 SIP/2.0\r\n",
            "Via: SIP/2.0/UDP 127.0.0.1:5061;branch=z9hG4bK-123;rport\r\n",
            "From: <sip:34020000001320000001@3402000000>;tag=abc\r\n",
            "To: <sip:34020000001320000001@3402000000>\r\n",
            "Call-ID: reg-1@127.0.0.1\r\n",
            "CSeq: 1 REGISTER\r\n",
            "Authorization: Digest username=\"34020000001320000001\", realm=\"3402000000\", nonce=\"SUPER_SECRET_NONCE\", uri=\"sip:3402000000\", response=\"SECRET_RESPONSE\", algorithm=SHA-256\r\n",
            "Content-Length: 0\r\n",
            "\r\n"
        );
        let report = SipMessage::inspect_text(raw);
        let msg = report.parsed.unwrap();
        assert_eq!(msg.cseq().unwrap().method, SipMethod::Register);
        assert!(report.tree.find_by_path("start_line").is_some());
        let dbg = format!("{msg:?}");
        assert!(!dbg.contains("SUPER_SECRET_NONCE"));
        assert!(!dbg.contains("SECRET_RESPONSE"));
        let auth = msg.authorization().unwrap().unwrap();
        assert!(!format!("{auth:?}").contains("SUPER_SECRET_NONCE"));
        assert!(!format!("{auth:?}").contains("SECRET_RESPONSE"));

        let uri = SipUri::parse("sip:admin:hunter2@192.168.1.10:5060?token=xyz").unwrap();
        assert!(!format!("{uri:?}").contains("hunter2"));
        assert!(!format!("{uri:?}").contains("xyz"));
    }

    #[test]
    fn tcp_keepalives_are_outside_sip_framing() {
        let ping = b"\r\n\r\n";
        for split in 0..ping.len() {
            assert_eq!(
                extract_sip_frame(&ping[..split]).unwrap(),
                SipFrameStatus::NeedMoreData
            );
        }
        assert_eq!(
            extract_sip_frame(ping).unwrap(),
            SipFrameStatus::KeepAlive(SipKeepAlive::Ping)
        );
        let mut input =
            b"\r\n\r\n\r\nSIP/2.0 200 OK\r\nContent-Length: 4\r\n\r\n\r\n\r\n".as_slice();
        for expected in [SipKeepAlive::Ping, SipKeepAlive::Pong] {
            assert_eq!(
                extract_sip_frame(input).unwrap(),
                SipFrameStatus::KeepAlive(expected)
            );
            input = &input[expected.as_bytes().len()..];
        }
        assert_eq!(
            extract_sip_frame(input).unwrap(),
            SipFrameStatus::Frame { len: input.len() }
        );
        assert!(matches!(
            extract_sip_frame(b"SIP/2.0 200 OK\r\n\r\n"),
            Err(SipFormatError::MissingHeader {
                header: "Content-Length"
            })
        ));
    }

    #[test]
    fn sip_ipv6_hostport_and_sent_by_preserve_ports_and_source_spans() {
        for (authority, host, port) in [
            ("[2001:db8::10:5070]", "2001:db8::10:5070", None),
            ("[2001:db8::10]:5070", "2001:db8::10", Some(5070)),
            ("[::ffff:127.0.0.1]:5060", "::ffff:127.0.0.1", Some(5060)),
            ("127.0.0.1:5070", "127.0.0.1", Some(5070)),
            ("example.org", "example.org", None),
        ] {
            let raw = format!("sip:{authority}");
            let uri = SipUri::parse(&raw).unwrap();
            assert_eq!(uri.host, host);
            assert_eq!(uri.port, port);
            assert_eq!(uri.try_to_wire_string().unwrap(), raw);
            assert_eq!(uri.redacted_string(), raw);
            let via = SipVia::parse(&format!("SIP/2.0/UDP {authority}")).unwrap();
            assert_eq!(via.host, host);
            assert_eq!(via.port, port);
        }
        let raw = "SIP/2.0/UDP [2001:db8::1] : 5070;received=2001:db8::2";
        let report = SipVia::inspect_text(raw);
        let via = report.parsed.unwrap();
        assert_eq!(via, SipVia::parse(raw).unwrap());
        assert_eq!(via.host, "2001:db8::1");
        assert_eq!(via.port, Some(5070));
        assert_eq!(via.received.as_deref(), Some("2001:db8::2"));
        for (path, token) in [("host", "2001:db8::1"), ("port", "5070")] {
            let node = report.tree.find_by_path(path).unwrap();
            assert_eq!(
                &raw[node.span.start.byte as usize..node.span.end.byte as usize],
                token
            );
            assert_eq!(
                report.tree.node_at_bit(node.span.start),
                wire_codec::BitHit::Node(node.id)
            );
        }
        assert!(SipUri::parse("sip:[::1] : 5070").is_err());
        for invalid in [
            "::1",
            "2001:db8::1:5070",
            "[::1",
            "[::1]x",
            "[127.0.0.1]",
            "[::1]:",
        ] {
            assert!(SipUri::parse(&format!("sip:{invalid}")).is_err());
            assert!(SipVia::parse(&format!("SIP/2.0/TCP {invalid}")).is_err());
        }
    }

    #[test]
    fn gb28181_sdp_uses_matching_unbracketed_origin_and_connection_addresses() {
        for (family, address) in [("IP4", "127.0.0.1"), ("IP6", "::1")] {
            let sdp = Gb28181Sdp::new_live(
                "34020000002000000001",
                address.parse().unwrap(),
                30_000,
                GbMediaTransport::Udp,
                "0100000001",
                false,
            );
            let text = sdp.try_to_wire_string().unwrap();
            assert!(text.contains(&format!("o={} 0 0 IN {family} {address}\r\n", sdp.owner_id)));
            assert!(text.contains(&format!("c=IN {family} {address}\r\n")));
            let report = Gb28181Sdp::inspect_text(&text);
            assert_eq!(report.parsed.unwrap(), sdp);
            assert_eq!(Gb28181Sdp::parse(&text).unwrap(), sdp);
            let node = report.tree.find_by_path("line[3].connection_ip").unwrap();
            assert_eq!(
                &text[node.span.start.byte as usize..node.span.end.byte as usize],
                address
            );
            assert_eq!(
                report.tree.node_at_bit(node.span.start),
                wire_codec::BitHit::Node(node.id)
            );
        }
        for invalid in [
            "IP4 ::1",
            "IP6 127.0.0.1",
            "IP6 [::1]",
            "IP6 2001:",
            "IP6 ::1 extra",
        ] {
            let text = format!("c=IN {invalid}\r\n");
            let report = Gb28181Sdp::inspect_text(&text);
            for parsed in [report.parsed, Gb28181Sdp::parse(&text)] {
                assert!(matches!(
                    parsed,
                    Err(SipFormatError::InvalidSdpField { field: "c" })
                ));
            }
            let node = report.tree.find_by_path("line[0].connection_ip").unwrap();
            assert_eq!(node.status, wire_codec::NodeStatus::Invalid);
        }
    }

    #[test]
    fn tcp_framing_handles_split_and_oversized_content_length() {
        let msg = SipMessage::response(200, "OK")
            .with_header("Call-ID", "c1")
            .with_header("CSeq", "1 MESSAGE")
            .with_body("Application/MANSCDP+xml", "<Notify/>");
        let wire = msg.try_to_wire_string().unwrap();
        assert_eq!(
            extract_sip_frame(&wire.as_bytes()[..12]).unwrap(),
            SipFrameStatus::NeedMoreData
        );
        assert_eq!(
            extract_sip_frame(wire.as_bytes()).unwrap(),
            SipFrameStatus::Frame { len: wire.len() }
        );
        let bad = "SIP/2.0 200 OK\r\nContent-Length: 999999\r\n\r\n";
        assert!(matches!(
            extract_sip_frame(bad.as_bytes()),
            Err(SipFormatError::ContentLengthTooLarge { .. })
        ));

        let conflicting = "SIP/2.0 200 OK\r\nContent-Length: 4\r\nl: 10\r\n\r\nabcd";
        assert!(matches!(
            extract_sip_frame(conflicting.as_bytes()),
            Err(SipFormatError::InvalidHeader {
                header: "Content-Length"
            })
        ));
        assert!(matches!(
            SipMessage::parse_text(conflicting),
            Err(SipFormatError::InvalidHeader {
                header: "Content-Length"
            })
        ));

        let identical = "SIP/2.0 200 OK\r\nContent-Length: 4\r\nl: 4\r\n\r\nabcd";
        assert_eq!(
            extract_sip_frame(identical.as_bytes()).unwrap(),
            SipFrameStatus::Frame {
                len: identical.len()
            }
        );
        assert_eq!(SipMessage::parse_text(identical).unwrap().body, "abcd");
    }

    #[test]
    fn ptz_assignments_distinguish_unsupported_conflicting_and_truncated_commands() {
        use wire_codec::{NodeStatus, ValueDomain, ValueKey, ValueStatus, WireInspect};

        // A.3.2, Table A.5 example 8 combines zoom out, tilt up and pan right.
        for (code, label, supported) in [
            (0x10, Some("ZoomIn"), true),
            (0x29, Some("ZoomOutRightUp"), false),
            (0x49, Some("IrisCloseFocusFar"), false),
            (0x82, Some("CallPreset"), true),
            (0x89, Some("AutoScan"), false),
            (0x03, Some("DirectionConflict"), false),
            (0x80, None, false),
        ] {
            let mut bytes = [0xA5, 0x0F, 1, code, 0, 1, 0, 0];
            bytes[7] = ptz_checksum(&bytes[..7]);
            let report = GbPtzCommand::inspect_slice(&bytes);
            assert_eq!(report.parsed.is_ok(), supported);
            assert_eq!(GbPtzCommand::from_bytes(&bytes).is_ok(), supported);
            let command = report.tree.find_by_path("command").unwrap();
            assert_eq!(command.value_info().map(|v| v.label), label);
            if let Some(info) = command.value_info() {
                assert_eq!(info.key, ValueKey::Exact(code.into()));
                assert_eq!(
                    info.status,
                    if code == 0x03 {
                        ValueStatus::Forbidden
                    } else {
                        ValueStatus::Assigned
                    }
                );
            }
            if supported {
                let arg = report.tree.find_by_path("data_two").unwrap();
                assert_eq!(arg.desc.semantics.domain, Some(ValueDomain::Contextual));
            } else {
                assert_eq!(command.status, NodeStatus::Invalid);
            }
        }
        let short = GbPtzCommand::inspect_slice(&[0xA5, 0x0F, 1]);
        assert!(short.parsed.is_err());
        let command = short.tree.find_by_path("command").unwrap();
        assert_eq!(command.status, NodeStatus::Truncated);
        assert!(command.value_info().is_none());
        let table = command.desc.semantics.values.unwrap();
        // Each two-bit control pair may be idle or choose one direction.
        for raw in 0u64..=0x4F {
            let conflict = raw & 3 == 3 || raw & 0xC == 0xC || raw & 0x30 == 0x30;
            let expected = if conflict {
                ValueStatus::Forbidden
            } else {
                ValueStatus::Assigned
            };
            assert_eq!(table.lookup(raw).unwrap().status, expected, "0x{raw:02X}");
        }
    }

    #[test]
    fn ptz_control_word_uses_one_checked_binary_and_embedded_grammar() {
        use bytes::{Buf, Bytes};
        use wire_codec::{BitHit, BitPos, NodeStatus, WireDecode, WireEncode, WireInspect};

        #[derive(Clone)]
        struct Split<'a>(&'a [u8], &'a [u8]);
        impl Buf for Split<'_> {
            fn remaining(&self) -> usize {
                self.0.len() + self.1.len()
            }
            fn chunk(&self) -> &[u8] {
                if self.0.is_empty() { self.1 } else { self.0 }
            }
            fn advance(&mut self, n: usize) {
                let first = n.min(self.0.len());
                self.0.advance(first);
                self.1.advance(n - first);
            }
        }

        let raw = [0xa5, 0x0f, 0xbc, 0x10, 0, 0, 0x5a, 0xda];
        let word = GbPtzCommand::try_new(0xabc, GbPtzAction::ZoomIn { speed: 5 }).unwrap();
        assert_eq!(word.address(), 0xabc);
        assert_eq!(word.action(), GbPtzAction::ZoomIn { speed: 5 });
        assert_eq!(word.to_bytes(), raw);
        assert_eq!(word.encode_to_vec().unwrap(), raw);
        let inspected = GbPtzCommand::inspect_bytes(Bytes::copy_from_slice(&raw));
        assert_eq!(inspected.parsed.unwrap(), word);
        for (path, start, end) in [
            ("version_byte.version_check", 12, 16),
            ("data_three.zoom_speed", 48, 52),
            ("data_three.address_high", 52, 56),
            ("checksum", 56, 64),
        ] {
            let node = inspected
                .tree
                .find_by_path(&format!("gb_ptz_command.{path}"))
                .unwrap();
            assert_eq!(node.span.start, BitPos::from_total_bits(0, start));
            assert_eq!(node.span.end, BitPos::from_total_bits(0, end));
            assert_eq!(
                inspected.tree.node_at_bit(node.span.start),
                BitHit::Node(node.id)
            );
        }
        for i in 0..raw.len() {
            assert!(GbPtzCommand::from_bytes(&raw[..i]).is_err());
            let short = GbPtzCommand::inspect_bytes(Bytes::copy_from_slice(&raw[..i]));
            assert!(short.parsed.is_err());
            assert!(!short.tree.diagnostics.is_empty());
            assert_eq!(
                GbPtzCommand::decode_exact(Split(&raw[..i], &raw[i..])).unwrap(),
                word
            );
        }
        let mut extra = raw.to_vec();
        extra.push(0);
        assert!(GbPtzCommand::from_bytes(&extra).is_err());
        assert!(
            GbPtzCommand::inspect_bytes(Bytes::from(extra))
                .parsed
                .is_err()
        );
        for (i, value, path) in [
            (1, 0x0e, "version_byte.version_check"),
            (3, 3, "command"),
            (7, 0, "checksum"),
        ] {
            let mut bad = raw;
            bad[i] = value;
            if i != 7 {
                bad[7] = ptz_checksum(&bad[..7]);
            }
            assert!(GbPtzCommand::from_bytes(&bad).is_err());
            let report = GbPtzCommand::inspect_bytes(Bytes::copy_from_slice(&bad));
            assert!(report.parsed.is_err());
            assert_eq!(
                report
                    .tree
                    .find_by_path(&format!("gb_ptz_command.{path}"))
                    .unwrap()
                    .status,
                NodeStatus::Invalid
            );
        }
        assert!(GbPtzCommand::try_new(0x1000, GbPtzAction::Stop).is_err());
        assert!(GbPtzCommand::try_new(0, GbPtzAction::ZoomIn { speed: 16 }).is_err());

        let msg = ManscdpMessage::DeviceControlPtz {
            sn: 7,
            device_id: "34020000001320000001".into(),
            ptz_cmd: word,
        };
        let xml = msg.to_xml().unwrap();
        let report = ManscdpMessage::inspect_text(&xml);
        assert_eq!(report.parsed.unwrap(), msg);
        let node = report
            .tree
            .find_by_path("manscdp_message.root.ptz_cmd")
            .unwrap();
        assert_eq!(&xml[node.span.byte_range()], "A50FBC1000005ADA");
        let attachment = report.tree.attachments_for(node.id).next().unwrap();
        assert_eq!(attachment.label, "ptz_command");
        assert_eq!(attachment.bytes.as_ref(), &raw);
        assert!(
            attachment
                .tree
                .find_by_path("gb_ptz_command.data_three.address_high")
                .is_some()
        );
    }

    #[test]
    fn manscdp_ptz_and_gb28181_sdp_roundtrip() {
        let ptz = GbPtzCommand::try_new(1, GbPtzAction::PanRight { speed: 0x20 }).unwrap();
        assert_eq!(GbPtzCommand::from_hex(&ptz.to_hex()).unwrap(), ptz);

        let cat = ManscdpMessage::CatalogResponse {
            sn: 42,
            device_id: "34020000001180000001".to_owned(),
            sum_num: 1,
            items: vec![CatalogItem {
                device_id: "34020000001320000001".to_owned(),
                name: "Cam & <One>".to_owned(),
                manufacturer: "YAMS".to_owned(),
                model: "Test".to_owned(),
                status: "ON".to_owned(),
                parental: Some("0".to_owned()),
                parent_id: None,
            }],
        };
        let xml = cat.to_xml().unwrap();
        let report = ManscdpMessage::inspect_text(&xml);
        assert_eq!(report.parsed.unwrap(), cat);

        let dtd = "<!DOCTYPE foo><Notify><CmdType>Keepalive</CmdType><SN>1</SN></Notify>";
        assert!(ManscdpMessage::parse(dtd).is_err());

        let sdp = Gb28181Sdp::new_live(
            "34020000002000000001",
            "127.0.0.1".parse().unwrap(),
            30_000,
            GbMediaTransport::TcpPassive,
            "0100000001",
            false,
        );
        let sdp_text = sdp.try_to_wire_string().unwrap();
        let sdp_report = Gb28181Sdp::inspect_text(&sdp_text);
        let parsed = sdp_report.parsed.unwrap();
        assert_eq!(parsed.transport, GbMediaTransport::TcpPassive);
        assert_eq!(parsed.ssrc_u32().unwrap(), Some(100_000_001));

        // Verify non-overlapping line scopes and exact `y=` span via find_by_path + node_at_bit.
        let y_pos = sdp_text.find("0100000001").unwrap();
        let y_node = sdp_report
            .tree
            .find_by_path("line[10].ssrc_y")
            .expect("line[10].ssrc_y should exist");
        assert_eq!(y_node.span.start.byte as usize, y_pos);
        assert_eq!(y_node.span.end.byte as usize, y_pos + 10);
        assert_eq!(
            sdp_report
                .tree
                .node_at_bit(wire_codec::BitPos::from_byte(y_pos + 2)),
            wire_codec::BitHit::Node(y_node.id)
        );

        // Verify top-level line spans are strictly ordered without overlap.
        let root_id = sdp_report.tree.root().expect("root node").id;
        let root_children: Vec<_> = sdp_report
            .tree
            .nodes
            .iter()
            .filter(|n| n.parent == Some(root_id))
            .collect();
        for w in root_children.windows(2) {
            assert!(
                w[0].span.end.byte <= w[1].span.start.byte,
                "overlapping SDP sibling spans: {:?} vs {:?}",
                w[0].span,
                w[1].span
            );
        }

        // Invalid `y=` must produce an Invalid node pinned to the bad token.
        let bad_sdp = sdp_text.replace("0100000001", "BADSSRC");
        let bad_report = Gb28181Sdp::inspect_text(&bad_sdp);
        assert!(bad_report.parsed.is_err());
        let bad_node = bad_report
            .tree
            .find_by_path("line[10].ssrc_y")
            .expect("invalid y= node must be retained");
        assert_eq!(bad_node.status, wire_codec::NodeStatus::Invalid);
    }

    #[test]
    fn sip_message_and_headers_inspect_spans_and_error_nodes() {
        let raw = concat!(
            "INVITE sip:34020000001320000001@127.0.0.1:5060 SIP/2.0\r\n",
            "Via: SIP/2.0/UDP 127.0.0.1:5061;branch=z9hG4bK-1\r\n",
            "CSeq: 7 INVITE\r\n",
            "Content-Length: 4\r\n",
            "\r\n",
            "abcd"
        );
        let report = SipMessage::inspect_text(raw);
        assert!(report.parsed.is_ok());
        let body_node = report.tree.find_by_path("body").expect("body node");
        assert_eq!(
            &raw[body_node.span.start.byte as usize..body_node.span.end.byte as usize],
            "abcd"
        );
        let hdr_node = report
            .tree
            .find_by_path("header[1].header_value")
            .expect("CSeq header value");
        assert_eq!(
            &raw[hdr_node.span.start.byte as usize..hdr_node.span.end.byte as usize],
            "7 INVITE"
        );
        assert_eq!(
            report.tree.node_at_bit(wire_codec::BitPos::from_byte(
                hdr_node.span.start.byte as usize + 1
            )),
            wire_codec::BitHit::Node(hdr_node.id)
        );

        let via_rep = SipVia::inspect_text("SIP/2.0/TCP 10.0.0.1:5060;branch=z9hG4bK-9;rport");
        assert!(via_rep.parsed.is_ok());
        assert_eq!(
            via_rep.tree.find_by_path("port").unwrap().span.start.byte,
            21
        );

        let cseq_bad = SipCSeq::inspect_text("abc INVITE");
        assert!(cseq_bad.parsed.is_err());
        assert_eq!(
            cseq_bad.tree.find_by_path("number").unwrap().status,
            wire_codec::NodeStatus::Invalid
        );

        let addr_rep =
            SipAddress::inspect_text("\"Cam\" <sip:34020000001320000001@3402000000>;tag=t1");
        assert!(addr_rep.parsed.is_ok());
        assert!(addr_rep.tree.find_by_path("uri").is_some());
        assert!(addr_rep.tree.find_by_path("tag").is_some());

        let auth_rep = SipAuthHeader::inspect_text(
            "Digest username=\"34020000001320000001\", realm=\"r\", nonce=\"n\", uri=\"u\", response=\"deadbeef\"",
        );
        assert!(auth_rep.parsed.is_ok());
        assert!(auth_rep.tree.find_by_path("scheme").is_some());
        assert!(auth_rep.tree.find_by_path("param[0]").is_some());
    }

    #[test]
    fn gb_device_id_validates_20_digits() {
        let id = GbDeviceId::try_new("34020000001320000001").unwrap();
        assert!(id.is_camera());
        assert_eq!(id.center_code(), "34020000");
        assert!(GbDeviceId::try_new("3402000000132").is_err());
        assert!(GbDeviceId::try_new("3402000000132000000A").is_err());
    }

    #[test]
    fn rejects_bare_lf_missing_tcp_content_length_and_crlf_injection() {
        let bare_lflf =
            "INVITE sip:a@127.0.0.1 SIP/2.0\r\nX-Test: foo\n\nContent-Length: 0\r\n\r\n";
        assert!(matches!(
            extract_sip_frame(bare_lflf.as_bytes()),
            Err(SipFormatError::InvalidHeader { header: "CRLF" })
        ));
        assert!(matches!(
            SipMessage::parse_text(bare_lflf),
            Err(SipFormatError::InvalidHeader { header: "CRLF" })
        ));

        let bare_lf_cl = "SIP/2.0 200 OK\r\nX-Test: a\nContent-Length: 99\r\n\r\n";
        assert!(matches!(
            extract_sip_frame(bare_lf_cl.as_bytes()),
            Err(SipFormatError::InvalidHeader { header: "CRLF" })
        ));
        assert!(matches!(
            SipMessage::parse_text(bare_lf_cl),
            Err(SipFormatError::InvalidHeader { header: "CRLF" })
        ));

        let bare_cr = "SIP/2.0 200 OK\r\nX-Test: a\rb\r\nContent-Length: 0\r\n\r\n";
        assert!(matches!(
            extract_sip_frame(bare_cr.as_bytes()),
            Err(SipFormatError::InvalidHeader { header: "CRLF" })
        ));
        assert!(matches!(
            SipMessage::parse_text(bare_cr),
            Err(SipFormatError::InvalidHeader { header: "CRLF" })
        ));

        let no_cl = "SIP/2.0 200 OK\r\nCall-ID: c1\r\n\r\n";
        assert!(matches!(
            extract_sip_frame(no_cl.as_bytes()),
            Err(SipFormatError::MissingHeader {
                header: "Content-Length"
            })
        ));

        assert!(SipHeader::try_new("X-Test", "ok\r\nInjected: 1").is_err());
        assert!(SipUri::parse("sip:user%0d%0aInjected@127.0.0.1:5060").is_err());
        assert!(SipUri::parse("sip:user\r\n@127.0.0.1:5060").is_err());
        let mut sdp = Gb28181Sdp::new_live(
            "34020000002000000001",
            "127.0.0.1".parse().unwrap(),
            30_000,
            GbMediaTransport::Udp,
            "0100000001",
            false,
        );
        sdp.session_name = "Play\r\na=evil:1".to_owned();
        assert!(sdp.try_to_wire_string().is_err());
        let bad_msg = SipMessage::response(200, "OK\r\nX-Evil: 1");
        assert!(bad_msg.try_to_wire_string().is_err());
        for line in ["s=one\rtwo", "f=one\0two", "o=\0 first", "a=one\rtwo"] {
            let body = format!("c=IN IP4 127.0.0.1\r\n{line}\r\n");
            assert!(Gb28181Sdp::parse(&body).is_err());
            assert!(Gb28181Sdp::inspect_text(&body).parsed.is_err());
        }
        let mut uri = SipUri::parse("sip:user@example.org").unwrap();
        uri.params = "transport=tcp\r\n".into();
        assert!(
            SipMessage::request(SipMethod::Invite, uri)
                .try_to_wire_string()
                .is_err()
        );
        let response = SipMessage::response(200, "OK").with_header("l", "9");
        assert!(response.try_to_wire_string().is_err());
        let replaced = response
            .with_body("text/plain", "abc")
            .try_to_wire_string()
            .unwrap();
        assert_eq!(replaced.matches("Content-Length:").count(), 1);
        assert!(!replaced.contains("\r\nl:"));
    }
}
