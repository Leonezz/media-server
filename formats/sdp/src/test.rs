/// taken from webrtc-rs: https://github.com/webrtc-rs/webrtc
mod tests {

    use url::Url;

    use crate::{
        attributes::{SDPAttribute, SDPTrivialAttribute},
        errors::SDPResult,
        reader::SessionDescriptionReader,
        session::{
            SDPAddress, SDPBandWidthInformation, SDPConnectionInformation, SDPEncryptionKeys,
            SDPMediaDescription, SDPMediaLine, SDPOrigin, SDPRangedPort, SDPRepeatTime,
            SDPTimeInformation, SDPTimeZoneAdjustment, Sdp,
        },
    };

    #[test]
    fn rejected_descriptions_never_format_ice_credentials_or_field_values() {
        use std::error::Error;
        use wire_codec::TextInspect;

        let header = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=live\r\nt=0 0\r\n";
        for text in [
            "a=ice-pwd:PRIVATE_PASSWORD\r\n".to_owned(),
            format!("{header}a=ptime:PRIVATE_DECIMAL\r\n"),
            format!("{header}m=video 5000 RTP/AVP 97\r\na=rtpmap:97 H264/PRIVATE_RATE\r\n"),
        ] {
            let plain = Sdp::parse(&text).unwrap_err();
            let inspected = Sdp::inspect_text(&text).parsed.unwrap_err();
            for err in [&plain, &inspected] {
                assert!(!format!("{err:?} {err}").contains("PRIVATE_"));
                if text.contains("PRIVATE_RATE") {
                    assert!(err.source().unwrap().is::<std::num::ParseIntError>());
                }
                if text.contains("PRIVATE_DECIMAL") {
                    assert!(err.source().unwrap().is::<std::num::ParseFloatError>());
                }
            }
        }
    }

    #[test]
    fn rtp_attributes_preserve_wire_text_and_only_expose_safe_debug_fields() {
        use crate::attributes::{fmtp::FormatParameters, rtpmap::RtpMap};
        use wire_codec::{BitHit, BitPos, TextInspect};

        let params = "97 profile=PRIVATE_PARAM";
        let fmtp = FormatParameters::inspect_text(params);
        let value = fmtp.parsed.unwrap();
        assert_eq!(value.to_string(), params);
        assert!(!format!("{value:?}").contains("PRIVATE_"));
        let node = fmtp.tree.find_by_path("params").unwrap();
        assert_eq!(&params[node.span.byte_range()], "profile=PRIVATE_PARAM");
        assert_eq!(
            fmtp.tree.node_at_bit(BitPos::from_byte(3)),
            BitHit::Node(node.id)
        );

        let raw = "97 PRIVATE_CODEC/48000/2";
        let map = RtpMap::inspect_text(raw);
        let value = map.parsed.unwrap();
        assert_eq!(value.to_string(), raw);
        assert!(!format!("{value:?}").contains("PRIVATE_"));
        for (tree, input) in [(&fmtp.tree, params), (&map.tree, raw)] {
            let mut end = 0;
            for field in tree.nodes.iter().skip(1) {
                let range = field.span.byte_range();
                assert_eq!(range.start, end);
                end = range.end;
            }
            assert_eq!(end, input.len());
        }
    }

    #[test]
    fn empty_attribute_values_fail_at_the_colon_boundary() {
        use crate::errors::SDPError;
        use wire_codec::{BitHit, BitPos, NodeStatus, TextInspect};

        let header = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=直播\r\nt=0 0\r\n";
        for attr in [
            "bundle-only:",
            "rtcp-mux-only:",
            "x-test:",
            "tool:",
            "recvonly:",
            "fmtp:",
        ] {
            assert!(matches!(
                attr.parse::<SDPAttribute>(),
                Err(SDPError::MissingAttributeValue(_))
            ));
            for (section, path) in [
                ("", "attributes"),
                ("m=audio 9 RTP/AVP 0\r\n", "media_description[0].attributes"),
            ] {
                let prefix = format!("{header}{section}a=x-test:前缀\r\na={attr}");
                let end = prefix.len();
                for suffix in ["", "\r\na=sendrecv\r\n"] {
                    let text = format!("{prefix}{suffix}");
                    let report = Sdp::inspect_text(&text);
                    for err in [Sdp::parse(&text).unwrap_err(), report.parsed.unwrap_err()] {
                        assert!(matches!(err, SDPError::MissingAttributeValue(_)));
                    }
                    let tree = report.tree;
                    assert!(tree.find_by_path(&format!("{path}[0].value")).is_some());
                    assert!(tree.find_by_path(&format!("{path}[2]")).is_none());
                    let colon = tree.find_by_path(&format!("{path}[1].colon")).unwrap();
                    assert_eq!(colon.span.byte_range(), end - 1..end);
                    assert_eq!(
                        tree.node_at_bit(BitPos::from_byte(end - 1)),
                        BitHit::Node(colon.id)
                    );
                    let missing = tree.find_by_path(&format!("{path}[1].value")).unwrap();
                    assert_eq!(missing.span.byte_range(), end..end);
                    assert_eq!(missing.status, NodeStatus::Invalid);
                    assert_eq!(tree.diagnostics.len(), 1);
                    assert_eq!(tree.diagnostics[0].node_id, missing.id);
                    assert_eq!(tree.diagnostics[0].span, missing.span);
                }
            }
        }
    }

    #[test]
    fn attribute_values_exclude_nul_and_embedded_line_breaks() {
        use wire_codec::TextInspect;

        for attr in ["x-test:a\0b", "x-test:a\rb", "x-test:a\nb"] {
            assert!(attr.parse::<SDPAttribute>().is_err());
        }
        let header = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=x\r\nt=0 0\r\n";
        for section in ["", "m=audio 9 RTP/AVP 0\r\n"] {
            for value in ["a\0b", "a\rb", "a\r"] {
                for next in ["", "a=sendrecv\r\n"] {
                    let prefix = format!("{header}{section}a=x-test:");
                    let text = format!("{prefix}{value}\r\n{next}");
                    let report = Sdp::inspect_text(&text);
                    assert!(report.parsed.is_err() && Sdp::parse(&text).is_err());
                    assert_eq!(report.tree.diagnostics.len(), 1);
                    assert_eq!(
                        report.tree.diagnostics[0].span.byte_range(),
                        prefix.len()..prefix.len() + value.len()
                    );
                }
            }
        }
    }

    #[test]
    fn attribute_values_preserve_bytes_and_property_attributes_round_trip() {
        use wire_codec::TextInspect;

        let header = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=直播\r\nt=0 0\r\n";
        for attr in [
            "bundle-only",
            "rtcp-mux-only",
            "sendonly",
            "x-test",
            "x-test: ",
            "x-test:\t",
            "x-test:甲:乙 \t",
            "control:*",
            "control:trackID=1",
        ] {
            assert_eq!(attr.parse::<SDPAttribute>().unwrap().to_string(), attr);
            let text = format!("{header}a={attr}\r\nm=audio 9 RTP/AVP 0\r\na={attr}\r\n");
            let report = Sdp::inspect_text(&text);
            for parsed in [Sdp::parse(&text).unwrap(), report.parsed.unwrap()] {
                assert_eq!(parsed.attributes[0].to_string(), attr);
                assert_eq!(parsed.media_description[0].attributes[0].to_string(), attr);
            }
            if let Some((_, value)) = attr.split_once(':') {
                for path in [
                    "attributes[0].value",
                    "media_description[0].attributes[0].value",
                ] {
                    let range = report.tree.find_by_path(path).unwrap().span.byte_range();
                    assert_eq!(&text[range], value);
                }
            }
        }
    }

    #[test]
    fn fmtp_preserves_parameter_bytes_and_rtpmap_accounts_for_trailing_whitespace() {
        use wire_codec::{BitHit, BitPos, TextInspect};

        let prefix = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=x\r\nt=0 0\r\nm=audio 9 RTP/AVP 96\r\n";
        for attr in ["fmtp:96 x=1 \t", "fmtp:96  "] {
            assert_eq!(attr.parse::<SDPAttribute>().unwrap().to_string(), attr);
            let text = format!("{prefix}a={attr}\r\n");
            let report = Sdp::inspect_text(&text);
            let params = report
                .tree
                .find_by_path("media_description[0].attributes[0].fmtp.params")
                .unwrap();
            assert_eq!(&text[params.span.byte_range()], &attr["fmtp:96 ".len()..]);
            assert_eq!(
                report.parsed.unwrap().media_description[0].attributes[0].to_string(),
                attr
            );
        }
        let empty = format!("{prefix}a=fmtp:96 ");
        assert!(Sdp::parse(&empty).is_err());
        let report = Sdp::inspect_text(&empty);
        assert!(report.parsed.is_err());
        let missing = report
            .tree
            .find_by_path("media_description[0].attributes[0].fmtp.params")
            .unwrap();
        assert_eq!(missing.span.byte_range(), empty.len()..empty.len());
        let text = format!("{prefix}a=rtpmap:96 opus/48000/2 \t\r\n");
        let report = Sdp::inspect_text(&text);
        assert!(report.parsed.is_ok());
        let end = text.len() - 2;
        let padding = report
            .tree
            .find_by_path("media_description[0].attributes[0].trailing_whitespace")
            .unwrap();
        assert_eq!(padding.span.byte_range(), end - 2..end);
        assert_eq!(
            report.tree.node_at_bit(BitPos::from_byte(end - 1)),
            BitHit::Node(padding.id)
        );
    }

    #[test]
    fn media_direction_is_a_property_attribute() {
        for name in ["recvonly", "sendrecv", "sendonly", "inactive"] {
            assert!(format!("{name}:1").parse::<SDPAttribute>().is_err());
            assert_eq!(name.parse::<SDPAttribute>().unwrap().to_string(), name);
        }
    }

    #[test]
    fn rejected_rtp_numbers_point_to_the_exact_media_section() {
        use crate::errors::SDPError;
        use wire_codec::{BitHit, BitPos, NodeStatus, TextInspect};
        use yams_diagnostics::{Diagnostic, DiagnosticReport, find_source};

        let head = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=\u{2603}\u{2606} PRIVATE_BAD\r\nt=0 0\r\nm=video 5000 RTP/AVP 97\r\na=fmtp:97 PRIVATE_BAD\r\nm=audio 5002 RTP/AVP 97\r\n";
        for (line, path) in [
            ("a=rtpmap:97 opus/PRIVATE_BAD/2", "rtpmap.clock_rate"),
            ("a=fmtp:PRIVATE_BAD stereo=1", "fmtp.fmt"),
        ] {
            let text = format!("{head}{line}\r\n");
            let start = text.rfind("PRIVATE_BAD").unwrap();
            let range = start..start + "PRIVATE_BAD".len();
            let inspected = Sdp::inspect_text(&text);
            let node = inspected
                .tree
                .find_by_path(&format!("media_description[1].attributes[0].{path}"))
                .unwrap();
            assert_eq!(node.span.byte_range(), range);
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(
                inspected.tree.node_at_bit(BitPos::from_byte(start)),
                BitHit::Node(node.id)
            );
            assert_eq!(inspected.tree.diagnostics[0].node_id, node.id);
            for err in [
                inspected.parsed.unwrap_err(),
                Sdp::parse(&text).unwrap_err(),
            ] {
                assert!(
                    matches!(&err, SDPError::InvalidInteger { range: Some(r), .. } if *r == range)
                );
                assert!(find_source::<std::num::ParseIntError>(&err).is_some());
                let report =
                    DiagnosticReport::capture(&err).with_fallback(err.diagnostic().unwrap());
                let rendered = format!("{err:?} {err} {report}");
                assert!(
                    rendered.contains(&format!("byte_offset={start}")),
                    "{rendered}"
                );
                let reader = path.split_once('.').unwrap().0;
                assert!(
                    rendered.contains(&format!("attributes/{reader}.rs:")),
                    "{rendered}"
                );
                assert!(!rendered.contains("PRIVATE_"));
            }
        }
    }

    #[test]
    fn blank_name_roundtrips_and_inspection_resolves_late_rtpmap() {
        use crate::{attributes::extension::SdpExtensionInspector, builder::SdpBuilder};
        use wire_codec::{InspectTextReader, TextInspectWith};
        struct Inspector(std::cell::Cell<bool>);
        impl SdpExtensionInspector for Inspector {
            fn inspect_fmtp_params<'a>(
                &self,
                pt: u8,
                name: Option<&str>,
                _: &'a str,
                _: &mut InspectTextReader<'a>,
            ) -> bool {
                assert_eq!((pt, name), (97, Some("H264")));
                self.0.set(true);
                false
            }
        }
        let sdp = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns= \r\nt=0 0\r\nm=video 5000 RTP/AVP 97\r\na=fmtp:97 packetization-mode=1\r\na=rtpmap:97 H264/90000\r\n";
        let mut parsed = Sdp::parse(sdp).unwrap();
        assert_eq!(parsed.session_name, " ");
        assert!(
            SdpBuilder::new(
                parsed.origin,
                parsed.session_name,
                parsed.time_information.remove(0)
            )
            .build()
            .unwrap()
            .to_string()
            .contains("s= \r\n")
        );
        let inspector = Inspector(std::cell::Cell::new(false));
        let _ = Sdp::inspect_text_with(sdp, &inspector);
        assert!(inspector.0.get());
    }

    #[test]
    fn payload_bindings_are_local_to_the_media_section() {
        use wire_codec::{TextInspect, ValueDomain, ValueKey};

        let text = concat!(
            "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=live\r\nt=0 0\r\n",
            "m=audio 5000 RTP/AVP 97\r\na=fmtp:97 stereo=1\r\na=rtpmap:97 opus/48000/2\r\n",
            "m=video 5002 RTP/AVP 97\r\na=fmtp:97 packetization-mode=1\r\na=rtpmap:97 H264/90000\r\n",
            "a=x-example:99\r\n",
        );
        let report = Sdp::inspect_text(text);
        let sdp = report.parsed.unwrap();
        for (index, (encoding, params)) in [("opus", "stereo=1"), ("H264", "packetization-mode=1")]
            .into_iter()
            .enumerate()
        {
            let media = &sdp.media_description[index];
            let payloads = media.rtp_payloads().unwrap();
            assert_eq!(payloads[0].map.encoding_name, encoding);
            assert_eq!(payloads[0].fmtp.unwrap().params, params);
            let node = |path: &str| {
                report
                    .tree
                    .find_by_path(&format!("media_description[{index}].{path}"))
                    .unwrap()
            };
            for path in [
                "media_line.format[0]",
                "attributes[0].fmtp.fmt",
                "attributes[0].fmtp.params",
                "attributes[1].rtpmap.payload_type",
            ] {
                assert_eq!(
                    node(path).desc.semantics.domain,
                    Some(ValueDomain::Negotiated),
                    "{path}"
                );
            }
            assert_eq!(
                node("media_line.protocol").value_info().unwrap().key,
                ValueKey::Text("RTP/AVP")
            );
            assert_eq!(
                node("attributes[0].name").value_info().unwrap().key,
                ValueKey::Text("fmtp")
            );
        }
        let extra = report
            .tree
            .find_by_path("media_description[1].attributes[2].name")
            .unwrap();
        assert!(extra.value_info().is_none());
        assert_eq!(&text[extra.span.byte_range()], "x-example");
    }

    #[test]
    fn session_bandwidth_resolves_the_modifier_separately_from_the_limit() {
        use crate::session::SDPBandwidthType;
        use wire_codec::{TextInspect, ValueKey};

        let text = concat!(
            "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=live\r\n",
            "b=AS:128\r\nb=X-AS:64\r\nt=0 0\r\n",
        );
        let report = Sdp::inspect_text(text);
        let session = report.parsed.unwrap();
        assert_eq!(session.to_string(), Sdp::parse(text).unwrap().to_string());
        let limit = &session.bandwidth_information[0];
        assert!(matches!(limit.bw_type, SDPBandwidthType::AS));
        assert_eq!(limit.bandwidth, 128);
        let node = |path| report.tree.find_by_path(path).unwrap();
        let modifier = node("bandwidth_information[0].bw_type");
        assert_eq!(&text[modifier.span.byte_range()], "AS");
        assert_eq!(modifier.value_info().unwrap().key, ValueKey::Text("AS"));
        let amount = node("bandwidth_information[0].bandwidth");
        assert_eq!(&text[amount.span.byte_range()], "128");
        let other = node("bandwidth_information[1].bw_type");
        assert_eq!(&text[other.span.byte_range()], "X-AS");
        assert!(other.value_info().is_none());
    }

    #[test]
    fn attribute_names_distinguish_deprecated_and_registered_extensions() {
        use wire_codec::{TextInspect, ValueStatus};

        let text = concat!(
            "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=live\r\nt=0 0\r\n",
            "a=cat:music\r\na=keywds:live\r\n",
            "m=audio 5000 RTP/AVP 0\r\na=control:track1\r\na=rtcp-mux\r\na=rtcp-mux-only\r\n",
        );
        let report = Sdp::inspect_text(text);
        assert!(report.parsed.is_ok());
        for name in ["attributes[0].name", "attributes[1].name"] {
            let attr = report.tree.find_by_path(name).unwrap();
            assert_eq!(attr.value_info().unwrap().status, ValueStatus::Deprecated);
        }
        for (index, spec) in [(0, "RFC 7826"), (1, "RFC 5761"), (2, "RFC 8858")] {
            let name = format!("media_description[0].attributes[{index}].name");
            let attr = report.tree.find_by_path(&name).unwrap();
            assert_eq!(attr.value_info().unwrap().status, ValueStatus::Assigned);
            assert_eq!(attr.semantics().refs().next().unwrap().spec.id, spec);
        }
    }

    #[test]
    fn payload_selection_uses_m_line_order_and_matching_attributes() {
        let sdp = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=live\r\nt=0 0\r\nm=video 5000 RTP/AVP 97 96\r\nc=IN IP4 127.0.0.1\r\na=rtpmap:96 VP8/90000\r\na=fmtp:98 packetization-mode=0\r\na=fmtp:97 packetization-mode=1\r\na=rtpmap:97 H264/90000\r\n";
        let parsed = Sdp::parse(sdp).unwrap();
        let selected = parsed.media_description[0].rtp_payloads().unwrap();
        assert_eq!(selected.len(), 2);
        assert_eq!(selected[0].map.payload_type, 97);
        assert_eq!(selected[0].fmtp.unwrap().fmt, 97);
        assert_eq!(selected[1].map.payload_type, 96);
        assert!(selected[1].fmtp.is_none());
        for conflict in [
            "a=rtpmap:97 VP9/90000\r\n",
            "a=fmtp:97 packetization-mode=2\r\n",
        ] {
            let parsed = Sdp::parse(&format!("{sdp}{conflict}")).unwrap();
            assert!(parsed.media_description[0].rtp_payloads().is_err());
        }
    }

    const CANONICAL_MARSHAL_SDP: &str = "v=0\r\n\
  o=jdoe 2890844526 2890842807 IN IP4 10.47.16.5\r\n\
  s=SDP Seminar\r\n\
  i=A Seminar on the session description protocol\r\n\
  u=http://www.example.com/seminars/sdp.pdf\r\n\
  e=j.doe@example.com (Jane Doe)\r\n\
  p=+1 617 555-6011\r\n\
  c=IN IP4 224.2.17.12/127\r\n\
  b=X-YZ:128\r\n\
  b=AS:12345\r\n\
  t=2873397496 2873404696\r\n\
  t=3034423619 3042462419\r\n\
  r=604800 3600 0 90000\r\n\
  z=2882844526 -3600 2898848070 0\r\n\
  k=prompt\r\n\
  a=candidate:0 1 UDP 2113667327 203.0.113.1 54400 typ host\r\n\
  a=recvonly\r\n\
  m=audio 49170 RTP/AVP 0\r\n\
  i=Vivamus a posuere nisl\r\n\
  c=IN IP4 203.0.113.1\r\n\
  b=X-YZ:128\r\n\
  k=prompt\r\n\
  a=sendrecv\r\n\
  m=video 51372 RTP/AVP 99\r\n\
  a=rtpmap:99 h263-1998/90000\r\n";

    #[test]
    fn test_unmarshal_marshal() {
        let input = CANONICAL_MARSHAL_SDP;
        let sdp = SessionDescriptionReader::new().read_from(input).unwrap();
        let output = format!("{}", sdp);
        assert_eq!(output, input);
    }

    #[test]
    fn test_marshal() -> SDPResult<()> {
        let sd = Sdp {
            version: 0,
            origin: SDPOrigin {
                user_name: "jdoe".to_string(),
                session_id: 2890844526,
                session_version: 2890842807,
                net_type: "IN".into(),
                addr_type: "IP4".into(),
                unicast_address: "10.47.16.5".to_string(),
            },
            session_name: "SDP Seminar".to_string(),
            session_information: Some("A Seminar on the session description protocol".to_string()),
            uri: Some(Url::parse("http://www.example.com/seminars/sdp.pdf")?),
            email_address: vec!["j.doe@example.com (Jane Doe)".to_owned()],
            phone_number: vec!["+1 617 555-6011".to_owned()],
            connection_information: Some(SDPConnectionInformation {
                net_type: "IN".into(),
                addr_type: "IP4".into(),
                connection_address: SDPAddress {
                    address: "224.2.17.12".to_string(),
                    ttl: Some(127),
                    range: None,
                },
            }),
            bandwidth_information: vec![
                SDPBandWidthInformation {
                    bw_type: "X-YZ".parse()?,
                    bandwidth: 128,
                },
                SDPBandWidthInformation {
                    bw_type: "AS".parse()?,
                    bandwidth: 12345,
                },
            ],
            time_information: vec![
                SDPTimeInformation {
                    start_time: 2873397496,
                    stop_time: 2873404696,
                    repeat_times: vec![],
                },
                SDPTimeInformation {
                    start_time: 3034423619,
                    stop_time: 3042462419,

                    repeat_times: vec![SDPRepeatTime {
                        interval: 604800,
                        duration: 3600,
                        offsets: vec![0, 90000],
                        time_zone_adjustment: vec![
                            SDPTimeZoneAdjustment {
                                adjustment_time: 2882844526,
                                offset: -3600,
                            },
                            SDPTimeZoneAdjustment {
                                adjustment_time: 2898848070,
                                offset: 0,
                            },
                        ],
                    }],
                },
            ],
            encryption_keys: Some(SDPEncryptionKeys {
                method: "prompt".to_string(),
                key: None,
            }),
            attributes: vec![
                SDPAttribute::Trivial(SDPTrivialAttribute {
                    name: "candidate".to_string(),
                    value: Some("0 1 UDP 2113667327 203.0.113.1 54400 typ host".to_string()),
                }),
                SDPAttribute::Trivial(SDPTrivialAttribute {
                    name: "recvonly".to_string(),
                    value: None,
                }),
            ],
            media_description: vec![
                SDPMediaDescription {
                    media_line: SDPMediaLine {
                        media_type: "audio".into(),
                        port: SDPRangedPort {
                            port: 49170,
                            range: None,
                        },
                        protocol: "RTP/AVP".into(),
                        format: vec!["0".to_string()],
                    },
                    media_title: Some("Vivamus a posuere nisl".to_string()),
                    connection_information: vec![SDPConnectionInformation {
                        net_type: "IN".into(),
                        addr_type: "IP4".into(),
                        connection_address: SDPAddress {
                            address: "203.0.113.1".to_string(),
                            ttl: None,
                            range: None,
                        },
                    }],
                    bandwidth: vec![SDPBandWidthInformation {
                        bw_type: "X-YZ".parse()?,
                        bandwidth: 128,
                    }],
                    encryption_key: Some(SDPEncryptionKeys {
                        method: "prompt".to_string(),
                        key: None,
                    }),
                    attributes: vec![SDPAttribute::Trivial(SDPTrivialAttribute {
                        name: "sendrecv".to_string(),
                        value: None,
                    })],
                },
                SDPMediaDescription {
                    media_line: SDPMediaLine {
                        media_type: "video".into(),
                        port: SDPRangedPort {
                            port: 51372,
                            range: None,
                        },
                        protocol: "RTP/AVP".into(),
                        format: vec!["99".to_string()],
                    },
                    media_title: None,
                    connection_information: vec![],
                    bandwidth: vec![],
                    encryption_key: None,
                    attributes: vec![SDPAttribute::Trivial(SDPTrivialAttribute {
                        name: "rtpmap".to_string(),
                        value: Some("99 h263-1998/90000".to_string()),
                    })],
                },
            ],
        };

        let actual = format!("{}", sd);
        assert!(
            actual == CANONICAL_MARSHAL_SDP,
            "error:\n\nEXPECTED:\n{CANONICAL_MARSHAL_SDP}\nACTUAL:\n{actual}\n!!!!\n"
        );

        Ok(())
    }

    #[allow(dead_code)]
    const BASE_SDP: &str = "v=0\r\n\
o=jdoe 2890844526 2890842807 IN IP4 10.47.16.5\r\n\
s=SDP Seminar\r\n";

    const SESSION_INFORMATION_SDP: &str = "v=0\r\n\
o=jdoe 2890844526 2890842807 IN IP4 10.47.16.5\r\n\
s=SDP Seminar\r\n\
i=A Seminar on the session description protocol\r\n\
t=3034423619 3042462419\r\n";

    // https://tools.ietf.org/html/rfc4566#section-5
    // Parsers SHOULD be tolerant and also accept records terminated
    // with a single newline character.
    const SESSION_INFORMATION_SDPLFONLY: &str = "v=0\n\
o=jdoe 2890844526 2890842807 IN IP4 10.47.16.5\n\
s=SDP Seminar\n\
i=A Seminar on the session description protocol\n\
t=3034423619 3042462419\n";

    // SessionInformationSDPCROnly = "v=0\r" +
    // 	"o=jdoe 2890844526 2890842807 IN IP4 10.47.16.5\r" +
    // 	"s=SDP Seminar\r"
    // 	"i=A Seminar on the session description protocol\r" +
    // 	"t=3034423619 3042462419\r"

    // Other SDP parsers (e.g. one in VLC media player) allow
    // empty lines.
    const SESSION_INFORMATION_SDPEXTRA_CRLF: &str = "v=0\r\n\
o=jdoe 2890844526 2890842807 IN IP4 10.47.16.5\r\n\
\r\n\
s=SDP Seminar\r\n\
\r\n\
i=A Seminar on the session description protocol\r\n\
\r\n\
t=3034423619 3042462419\r\n\
\r\n";

    const URI_SDP: &str = "v=0\r\n\
o=jdoe 2890844526 2890842807 IN IP4 10.47.16.5\r\n\
s=SDP Seminar\r\n\
u=http://www.example.com/seminars/sdp.pdf\r\n\
t=3034423619 3042462419\r\n";

    const EMAIL_ADDRESS_SDP: &str = "v=0\r\n\
o=jdoe 2890844526 2890842807 IN IP4 10.47.16.5\r\n\
s=SDP Seminar\r\n\
e=j.doe@example.com (Jane Doe)\r\n\
t=3034423619 3042462419\r\n";

    const PHONE_NUMBER_SDP: &str = "v=0\r\n\
o=jdoe 2890844526 2890842807 IN IP4 10.47.16.5\r\n\
s=SDP Seminar\r\n\
p=+1 617 555-6011\r\n\
t=3034423619 3042462419\r\n";

    const SESSION_CONNECTION_INFORMATION_SDP: &str = "v=0\r\n\
o=jdoe 2890844526 2890842807 IN IP4 10.47.16.5\r\n\
s=SDP Seminar\r\n\
c=IN IP4 224.2.17.12/127\r\n\
t=3034423619 3042462419\r\n";

    const SESSION_BANDWIDTH_SDP: &str = "v=0\r\n\
o=jdoe 2890844526 2890842807 IN IP4 10.47.16.5\r\n\
s=SDP Seminar\r\n\
b=X-YZ:128\r\n\
b=AS:12345\r\n\
t=3034423619 3042462419\r\n";
    #[allow(dead_code)]
    const TIMING_SDP: &str = "v=0\r\n\
o=jdoe 2890844526 2890842807 IN IP4 10.47.16.5\r\n\
s=SDP Seminar\r\n\
t=2873397496 2873404696\r\n";

    // Short hand time notation is converted into NTP timestamp format in
    // seconds. Because of that unittest comparisons will fail as the same time
    // will be expressed in different units.
    const REPEAT_TIMES_SDP: &str = "v=0\r\n\
o=jdoe 2890844526 2890842807 IN IP4 10.47.16.5\r\n\
s=SDP Seminar\r\n\
t=2873397496 2873404696\r\n\
r=604800 3600 0 90000\r\n\
r=3d 2h 0 21h\r\n";

    const REPEAT_TIMES_SDPEXPECTED: &str = "v=0\r\n\
o=jdoe 2890844526 2890842807 IN IP4 10.47.16.5\r\n\
s=SDP Seminar\r\n\
t=2873397496 2873404696\r\n\
r=604800 3600 0 90000\r\n\
r=259200 7200 0 75600\r\n";

    const REPEAT_TIMES_OVERFLOW_SDP: &str = "v=0\r\n\
o=jdoe 2890844526 2890842807 IN IP4 10.47.16.5\r\n\
s=SDP Seminar\r\n\
t=2873397496 2873404696\r\n\
r=604800 3600 0 90000\r\n\
r=106751991167301d 2h 0 21h\r\n";

    const REPEAT_TIMES_SDPEXTRA_CRLF: &str = "v=0\r\n\
o=jdoe 2890844526 2890842807 IN IP4 10.47.16.5\r\n\
s=SDP Seminar\r\n\
t=2873397496 2873404696\r\n\
r=604800 3600 0 90000\r\n\
r=259200 7200 0 75600\r\n\
\r\n";

    // The expected value looks a bit different for the same reason as mentioned
    // above regarding RepeatTimes.
    const TIME_ZONES_SDP: &str = "v=0\r\n\
o=jdoe 2890844526 2890842807 IN IP4 10.47.16.5\r\n\
s=SDP Seminar\r\n\
t=2873397496 2873404696\r\n\
r=2882844526 -1h 2898848070 0\r\n";

    const TIME_ZONES_SDPEXPECTED: &str = "v=0\r\n\
o=jdoe 2890844526 2890842807 IN IP4 10.47.16.5\r\n\
s=SDP Seminar\r\n\
t=2873397496 2873404696\r\n\
r=2882844526 -3600 2898848070 0\r\n";
    #[allow(dead_code)]
    const TIME_ZONES_SDP2: &str = "v=0\r\n\
o=jdoe 2890844526 2890842807 IN IP4 10.47.16.5\r\n\
s=SDP Seminar\r\n\
t=2873397496 2873404696\r\n\
z=2882844526 -3600 2898848070 0\r\n";
    #[allow(dead_code)]
    const TIME_ZONES_SDP2EXTRA_CRLF: &str = "v=0\r\n\
o=jdoe 2890844526 2890842807 IN IP4 10.47.16.5\r\n\
s=SDP Seminar\r\n\
t=2873397496 2873404696\r\n\
z=2882844526 -3600 2898848070 0\r\n\
\r\n";

    const SESSION_ENCRYPTION_KEY_SDP: &str = "v=0\r\n\
o=jdoe 2890844526 2890842807 IN IP4 10.47.16.5\r\n\
s=SDP Seminar\r\n\
t=2873397496 2873404696\r\n\
k=prompt\r\n";

    const SESSION_ENCRYPTION_KEY_SDPEXTRA_CRLF: &str = "v=0\r\n\
o=jdoe 2890844526 2890842807 IN IP4 10.47.16.5\r\n\
s=SDP Seminar\r\n\
t=2873397496 2873404696\r\n\
k=prompt\r\n
\r\n";

    const SESSION_ATTRIBUTES_SDP: &str = "v=0\r\n\
o=jdoe 2890844526 2890842807 IN IP4 10.47.16.5\r\n\
s=SDP Seminar\r\n\
t=2873397496 2873404696\r\n\
a=rtpmap:96 opus/48000\r\n";

    const MEDIA_NAME_SDP: &str = "v=0\r\n\
o=jdoe 2890844526 2890842807 IN IP4 10.47.16.5\r\n\
s=SDP Seminar\r\n\
t=2873397496 2873404696\r\n\
m=video 51372 RTP/AVP 99\r\n\
m=audio 54400 RTP/SAVPF 0 96\r\n";

    const MEDIA_NAME_SDPEXTRA_CRLF: &str = "v=0\r\n\
o=jdoe 2890844526 2890842807 IN IP4 10.47.16.5\r\n\
s=SDP Seminar\r\n\
t=2873397496 2873404696\r\n\
m=video 51372 RTP/AVP 99\r\n\
m=audio 54400 RTP/SAVPF 0 96\r\n
\r\n";

    const MEDIA_TITLE_SDP: &str = "v=0\r\n\
o=jdoe 2890844526 2890842807 IN IP4 10.47.16.5\r\n\
s=SDP Seminar\r\n\
t=2873397496 2873404696\r\n\
m=video 51372 RTP/AVP 99\r\n\
m=audio 54400 RTP/SAVPF 0 96\r\n\
i=Vivamus a posuere nisl\r\n";

    const MEDIA_CONNECTION_INFORMATION_SDP: &str = "v=0\r\n\
o=jdoe 2890844526 2890842807 IN IP4 10.47.16.5\r\n\
s=SDP Seminar\r\n\
t=2873397496 2873404696\r\n\
m=video 51372 RTP/AVP 99\r\n\
m=audio 54400 RTP/SAVPF 0 96\r\n\
c=IN IP4 203.0.113.1\r\n";

    const MEDIA_CONNECTION_INFORMATION_SDPEXTRA_CRLF: &str = "v=0\r\n\
o=jdoe 2890844526 2890842807 IN IP4 10.47.16.5\r\n\
s=SDP Seminar\r\n\
t=2873397496 2873404696\r\n\
m=video 51372 RTP/AVP 99\r\n\
m=audio 54400 RTP/SAVPF 0 96\r\n\
c=IN IP4 203.0.113.1\r\n\
\r\n";
    #[allow(dead_code)]
    const MEDIA_DESCRIPTION_OUT_OF_ORDER_SDP: &str = "v=0\r\n\
o=jdoe 2890844526 2890842807 IN IP4 10.47.16.5\r\n\
s=SDP Seminar\r\n\
t=2873397496 2873404696\r\n\
m=video 51372 RTP/AVP 99\r\n\
m=audio 54400 RTP/SAVPF 0 96\r\n\
a=rtpmap:99 h263-1998/90000\r\n\
a=candidate:0 1 UDP 2113667327 203.0.113.1 54400 typ host\r\n\
c=IN IP4 203.0.113.1\r\n\
i=Vivamus a posuere nisl\r\n";
    #[allow(dead_code)]
    const MEDIA_DESCRIPTION_OUT_OF_ORDER_SDPACTUAL: &str = "v=0\r\n\
o=jdoe 2890844526 2890842807 IN IP4 10.47.16.5\r\n\
s=SDP Seminar\r\n\
t=2873397496 2873404696\r\n\
m=video 51372 RTP/AVP 99\r\n\
m=audio 54400 RTP/SAVPF 0 96\r\n\
i=Vivamus a posuere nisl\r\n\
c=IN IP4 203.0.113.1\r\n\
a=rtpmap:99 h263-1998/90000\r\n\
a=candidate:0 1 UDP 2113667327 203.0.113.1 54400 typ host\r\n";

    const MEDIA_BANDWIDTH_SDP: &str = "v=0\r\n\
o=jdoe 2890844526 2890842807 IN IP4 10.47.16.5\r\n\
s=SDP Seminar\r\n\
t=2873397496 2873404696\r\n\
m=video 51372 RTP/AVP 99\r\n\
m=audio 54400 RTP/SAVPF 0 96\r\n\
b=X-YZ:128\r\n\
b=AS:12345\r\n";

    const MEDIA_TRANSPORT_BANDWIDTH_SDP: &str = "v=0\r\n\
o=jdoe 2890844526 2890842807 IN IP4 10.47.16.5\r\n\
s=SDP Seminar\r\n\
t=2873397496 2873404696\r\n\
m=video 51372 RTP/AVP 99\r\n\
m=audio 54400 RTP/SAVPF 0 96\r\n\
b=AS:12345\r\n\
b=TIAS:12345\r\n";

    const MEDIA_ENCRYPTION_KEY_SDP: &str = "v=0\r\n\
o=jdoe 2890844526 2890842807 IN IP4 10.47.16.5\r\n\
s=SDP Seminar\r\n\
t=2873397496 2873404696\r\n\
m=video 51372 RTP/AVP 99\r\n\
m=audio 54400 RTP/SAVPF 0 96\r\n\
k=prompt\r\n";

    const MEDIA_ENCRYPTION_KEY_SDPEXTRA_CRLF: &str = "v=0\r\n\
o=jdoe 2890844526 2890842807 IN IP4 10.47.16.5\r\n\
s=SDP Seminar\r\n\
t=2873397496 2873404696\r\n\
m=video 51372 RTP/AVP 99\r\n\
m=audio 54400 RTP/SAVPF 0 96\r\n\
k=prompt\r\n\
\r\n";

    const MEDIA_ATTRIBUTES_SDP: &str = "v=0\r\n\
o=jdoe 2890844526 2890842807 IN IP4 10.47.16.5\r\n\
s=SDP Seminar\r\n\
t=2873397496 2873404696\r\n\
m=video 51372 RTP/AVP 99\r\n\
m=audio 54400 RTP/SAVPF 0 96\r\n\
a=rtpmap:99 h263-1998/90000\r\n\
a=candidate:0 1 UDP 2113667327 203.0.113.1 54400 typ host\r\n\
a=rtcp-fb:97 ccm fir\r\n\
a=rtcp-fb:97 nack\r\n\
a=rtcp-fb:97 nack pli\r\n";

    const CANONICAL_UNMARSHAL_SDP: &str = "v=0\r\n\
o=jdoe 2890844526 2890842807 IN IP4 10.47.16.5\r\n\
s=SDP Seminar\r\n\
i=A Seminar on the session description protocol\r\n\
u=http://www.example.com/seminars/sdp.pdf\r\n\
e=j.doe@example.com (Jane Doe)\r\n\
p=+1 617 555-6011\r\n\
c=IN IP4 224.2.17.12/127\r\n\
b=X-YZ:128\r\n\
b=AS:12345\r\n\
t=2873397496 2873404696\r\n\
t=3034423619 3042462419\r\n\
r=604800 3600 0 90000\r\n\
z=2882844526 -3600 2898848070 0\r\n\
k=prompt\r\n\
a=candidate:0 1 UDP 2113667327 203.0.113.1 54400 typ host\r\n\
a=recvonly\r\n\
m=audio 49170 RTP/AVP 0\r\n\
i=Vivamus a posuere nisl\r\n\
c=IN IP4 203.0.113.1\r\n\
b=X-YZ:128\r\n\
k=prompt\r\n\
a=sendrecv\r\n\
m=video 51372 RTP/AVP 99\r\n\
a=rtpmap:99 h263-1998/90000\r\n";

    #[test]
    fn test_round_trip() -> SDPResult<()> {
        let tests = vec![
            (
                "SessionInformationSDPLFOnly",
                SESSION_INFORMATION_SDPLFONLY,
                Some(SESSION_INFORMATION_SDP),
            ),
            (
                "SessionInformationSDPExtraCRLF",
                SESSION_INFORMATION_SDPEXTRA_CRLF,
                Some(SESSION_INFORMATION_SDP),
            ),
            ("SessionInformation", SESSION_INFORMATION_SDP, None),
            ("URI", URI_SDP, None),
            ("EmailAddress", EMAIL_ADDRESS_SDP, None),
            ("PhoneNumber", PHONE_NUMBER_SDP, None),
            (
                "RepeatTimesSDPExtraCRLF",
                REPEAT_TIMES_SDPEXTRA_CRLF,
                Some(REPEAT_TIMES_SDPEXPECTED),
            ),
            (
                "SessionConnectionInformation",
                SESSION_CONNECTION_INFORMATION_SDP,
                None,
            ),
            ("SessionBandwidth", SESSION_BANDWIDTH_SDP, None),
            ("SessionEncryptionKey", SESSION_ENCRYPTION_KEY_SDP, None),
            (
                "SessionEncryptionKeyExtraCRLF",
                SESSION_ENCRYPTION_KEY_SDPEXTRA_CRLF,
                Some(SESSION_ENCRYPTION_KEY_SDP),
            ),
            ("SessionAttributes", SESSION_ATTRIBUTES_SDP, None),
            //? no repeat no zone
            // (
            //     "TimeZonesSDP2ExtraCRLF",
            //     TIME_ZONES_SDP2EXTRA_CRLF,
            //     Some(TIME_ZONES_SDP2),
            // ),
            ("MediaName", MEDIA_NAME_SDP, None),
            (
                "MediaNameExtraCRLF",
                MEDIA_NAME_SDPEXTRA_CRLF,
                Some(MEDIA_NAME_SDP),
            ),
            ("MediaTitle", MEDIA_TITLE_SDP, None),
            (
                "MediaConnectionInformation",
                MEDIA_CONNECTION_INFORMATION_SDP,
                None,
            ),
            (
                "MediaConnectionInformationExtraCRLF",
                MEDIA_CONNECTION_INFORMATION_SDPEXTRA_CRLF,
                Some(MEDIA_CONNECTION_INFORMATION_SDP),
            ),
            //@ QUOTE: Some lines in each description are required and some are optional, but when present, they must appear in exactly the order given here.
            //@ sdp lines shoud be in order
            // (
            //     "MediaDescriptionOutOfOrder",
            //     MEDIA_DESCRIPTION_OUT_OF_ORDER_SDP,
            //     Some(MEDIA_DESCRIPTION_OUT_OF_ORDER_SDPACTUAL),
            // ),
            ("MediaBandwidth", MEDIA_BANDWIDTH_SDP, None),
            (
                "MediaTransportBandwidth",
                MEDIA_TRANSPORT_BANDWIDTH_SDP,
                None,
            ),
            ("MediaEncryptionKey", MEDIA_ENCRYPTION_KEY_SDP, None),
            (
                "MediaEncryptionKeyExtraCRLF",
                MEDIA_ENCRYPTION_KEY_SDPEXTRA_CRLF,
                Some(MEDIA_ENCRYPTION_KEY_SDP),
            ),
            ("MediaAttributes", MEDIA_ATTRIBUTES_SDP, None),
            ("CanonicalUnmarshal", CANONICAL_UNMARSHAL_SDP, None),
        ];

        for (name, sdp_str, expected) in tests {
            let sdp = SessionDescriptionReader::new().read_from(sdp_str);

            if let Ok(sdp) = sdp {
                let actual = format!("{}", sdp);
                if let Some(expected) = expected {
                    assert_eq!(actual.as_str(), expected, "{name}\n{sdp_str}");
                } else {
                    assert_eq!(actual.as_str(), sdp_str, "{name}\n{sdp_str}");
                }
            } else {
                println!("{:?}", sdp);
                panic!("{name}\n{sdp_str}");
            }
        }

        Ok(())
    }

    #[test]
    fn test_unmarshal_repeat_times() -> SDPResult<()> {
        let sdp = SessionDescriptionReader::new().read_from(REPEAT_TIMES_SDP)?;
        let actual = format!("{}", sdp);
        assert_eq!(actual.as_str(), REPEAT_TIMES_SDPEXPECTED);
        Ok(())
    }

    #[test]
    fn test_unmarshal_repeat_times_overflow() -> SDPResult<()> {
        let result = SessionDescriptionReader::new().read_from(REPEAT_TIMES_OVERFLOW_SDP);
        if let Err(err) = result {
            println!("{:?}", err);
        } else {
            panic!();
        }
        Ok(())
    }

    #[test]
    fn test_unmarshal_time_zones() -> SDPResult<()> {
        let sdp = SessionDescriptionReader::new().read_from(TIME_ZONES_SDP)?;
        let actual = format!("{}", sdp);
        assert_eq!(actual.as_str(), TIME_ZONES_SDPEXPECTED);
        Ok(())
    }
}

mod builder_tests {
    use std::net::{Ipv4Addr, Ipv6Addr};

    use crate::{
        builder::{SdpBuilder, SdpMediaBuilder},
        errors::SDPResult,
        session::{
            SDPConnectionInformation, SDPMediaProtocol, SDPMediaType, SDPOrigin,
            SDPTimeInformation, Sdp,
        },
    };

    fn origin() -> SDPOrigin {
        SDPOrigin {
            user_name: "-".into(),
            session_id: 123,
            session_version: 4,
            unicast_address: "127.0.0.1".into(),
            ..Default::default()
        }
    }

    fn session() -> SdpBuilder {
        SdpBuilder::new(origin(), "直播".into(), SDPTimeInformation::permanent())
    }

    fn media(format: &str) -> SdpMediaBuilder {
        SdpMediaBuilder::new(
            SDPMediaType::Video,
            0.into(),
            SDPMediaProtocol::RtpAvp,
            format.into(),
        )
    }

    #[test]
    fn builder_rejects_empty_attribute_values_and_keeps_extension_whitespace() {
        use crate::attributes::{SDPAttribute, SDPTrivialAttribute};

        let extension = |value: &str| {
            SDPAttribute::Trivial(SDPTrivialAttribute {
                name: "x-test".to_owned(),
                value: Some(value.to_owned()),
            })
        };
        let build = |attr| {
            session()
                .connection_info(SDPConnectionInformation::unicast(
                    Ipv4Addr::UNSPECIFIED.into(),
                ))
                .attribute(attr)
                .media_description(media("96"))
                .build()
        };
        assert!(build(extension("")).is_err());
        assert!(build(SDPAttribute::Tool(String::new())).is_err());
        let sdp = build(extension(" \t")).unwrap();
        assert_eq!(
            Sdp::parse(&sdp.to_string()).unwrap().attributes[0].to_string(),
            "x-test: \t"
        );
    }

    #[test]
    fn session_or_media_connection_and_rejected_ports_round_trip() -> SDPResult<()> {
        let session_connection = SDPConnectionInformation::unicast(Ipv4Addr::UNSPECIFIED.into());
        let media_connection = SDPConnectionInformation::unicast(Ipv6Addr::LOCALHOST.into());

        let shared = session()
            .connection_info(session_connection)
            .time_info(SDPTimeInformation {
                start_time: 100,
                stop_time: 200,
                repeat_times: Vec::new(),
            })
            .media_description(media("96").media_format("97".into()))
            .media_description(media("98").connection(media_connection.clone()))
            .build()?;
        let wire = shared.to_string();
        let parsed = Sdp::parse(&wire)?;
        assert_eq!(parsed.session_name, "直播");
        assert_eq!(parsed.time_information.len(), 2);
        assert_eq!(parsed.media_description[0].media_line.port.port, 0);
        assert_eq!(parsed.media_description[0].media_line.format, ["96", "97"]);
        assert_eq!(parsed.to_string(), wire);

        let per_media = session()
            .media_description(media("96").connection(media_connection.clone()))
            .build()?;
        assert_eq!(
            Sdp::parse(&per_media.to_string())?.to_string(),
            per_media.to_string()
        );
        assert!(
            session()
                .media_description(media("96").connection(media_connection))
                .media_description(media("98"))
                .build()
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn rejects_invalid_required_fields_and_injected_lines() {
        let connection = SDPConnectionInformation::unicast(Ipv4Addr::LOCALHOST.into());
        let complete = || session().connection_info(connection.clone());
        let mut invalid = origin();
        invalid.user_name = "two words".into();
        assert!(
            SdpBuilder::new(invalid, "-".into(), SDPTimeInformation::permanent())
                .build()
                .is_err()
        );
        for name in ["", "  ", "test\r\na=inactive"] {
            assert!(
                SdpBuilder::new(origin(), name.into(), SDPTimeInformation::permanent())
                    .build()
                    .is_err()
            );
        }
        for format in ["", "96 97", "96\nm=video"] {
            assert!(complete().media_description(media(format)).build().is_err());
            assert!(
                complete()
                    .media_description(media("96").media_format(format.into()))
                    .build()
                    .is_err()
            );
        }
        for (name, value) in [("control", "track1\r\na=inactive"), ("rtpmap", "bad")] {
            assert!(
                complete()
                    .trivial_attribute(name.into(), Some(value.into()))
                    .build()
                    .is_err()
            );
        }

        let mut invalid = connection;
        invalid.connection_address.ttl = Some(256);
        assert!(session().connection_info(invalid).build().is_err());
    }
}
