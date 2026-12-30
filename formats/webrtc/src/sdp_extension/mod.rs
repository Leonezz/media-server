pub mod rfc4585;
pub mod rfc5576;
pub mod rfc8122;
pub mod rfc8285;
pub mod rfc8445;
pub mod rfc8830;
pub mod rfc8840;
pub mod rfc8841;
pub mod rfc8843;
pub mod rfc8851;
pub mod rfc8853;

use sdp_formats::attributes::extension::{attribute_value, required_token};

fn identifier_value<'a>(
    attr: &'a sdp_formats::attributes::SDPAttribute,
    name: &'static str,
) -> Result<&'a str, sdp_formats::errors::SDPError> {
    let value = attribute_value(attr, name)?.trim();
    if value.is_empty() {
        return Err(sdp_formats::errors::SDPError::MissingAttributeValue(name));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use std::{
        error::Error as _,
        fmt::Debug,
        num::{IntErrorKind, ParseIntError},
        str::FromStr,
    };

    use super::{
        rfc4585::RtcpFb,
        rfc5576::{Ssrc, SsrcGroup},
        rfc8122::{Fingerprint, Setup, SetupRole},
        rfc8285::ExtMap,
        rfc8445::{
            Candidate, CandidateAddress, CandidateType, IceOption, IceOptions, IcePwd, IceUfrag,
        },
        rfc8830::{Msid, MsidSemantic},
        rfc8843::{Group, Mid},
        rfc8851::{Rid, RidDirection},
        rfc8853::Simulcast,
    };
    use sdp_formats::{
        attributes::{
            SDPAttribute, SDPTrivialAttribute, extension::SdpAttributeExtension, rtcp::RtcpMux,
        },
        errors::SDPError,
        session::{SDPAttrManager, Sdp},
    };
    use wire_codec::{BitHit, BitPos, NodeStatus, TextInspect};

    fn attribute<T: SdpAttributeExtension>(value: &str) -> SDPAttribute {
        SDPAttribute::Trivial(SDPTrivialAttribute {
            name: T::attr_name().to_owned(),
            value: Some(value.to_owned()),
        })
    }

    fn rejected<T>(raw: &str, node_name: &str, token: &str) -> [SDPError; 3]
    where
        T: TextInspect<Error = SDPError> + FromStr<Err = SDPError> + SdpAttributeExtension + Debug,
    {
        let report = T::inspect_text(raw);
        let start = raw.rfind(token).unwrap();
        let range = start..start + token.len();
        let [diag] = report.tree.diagnostics.as_slice() else {
            panic!("expected one field diagnostic");
        };
        let node = report.tree.get(diag.node_id).unwrap();
        assert_eq!(node.name(), node_name);
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(node.span.byte_range(), range);
        assert_eq!(diag.span, node.span);
        if !range.is_empty() {
            assert!(matches!(&node.value, wire_codec::SyntaxValue::Text(raw) if raw == token));
            assert_eq!(
                report.tree.node_at_bit(BitPos::from_byte(start)),
                BitHit::Node(node.id)
            );
        }
        let errors = [
            raw.parse::<T>().unwrap_err(),
            report.parsed.unwrap_err(),
            T::try_from_attr(&attribute::<T>(raw)).unwrap_err(),
        ];
        for error in &errors {
            assert_eq!(diag.message, error.to_string());
            assert!(!format!("{error:?} {error}").contains("PRIVATE"));
        }
        errors
    }

    #[test]
    fn integer_failures_keep_the_parser_source_and_original_token_range() {
        fn check<T>(raw: &str, node: &str, token: &str, field: &str, file: &str, kind: IntErrorKind)
        where
            T: TextInspect<Error = SDPError>
                + FromStr<Err = SDPError>
                + SdpAttributeExtension
                + Debug,
        {
            let start = raw.rfind(token).unwrap();
            for error in rejected::<T>(raw, node, token) {
                let SDPError::InvalidInteger {
                    field: actual,
                    origin,
                    range: Some(range),
                    ..
                } = &error
                else {
                    panic!("expected a located integer error");
                };
                assert_eq!(*actual, field);
                assert!(origin.file().ends_with(file));
                assert_eq!(*range, start..start + token.len());
                assert_eq!(
                    error
                        .source()
                        .unwrap()
                        .downcast_ref::<ParseIntError>()
                        .unwrap()
                        .kind(),
                    &kind
                );
            }
        }
        check::<Ssrc>(
            "\u{3000}PRIVATE_ID cname:PRIVATE_CNAME",
            "id",
            "PRIVATE_ID",
            "ssrc.id",
            "rfc5576.rs",
            IntErrorKind::InvalidDigit,
        );
        check::<SsrcGroup>(
            "\u{2603}\u{2606}PRIVATE_ID 7 PRIVATE_ID",
            "ssrc",
            "PRIVATE_ID",
            "ssrc-group.ssrc",
            "rfc5576.rs",
            IntErrorKind::InvalidDigit,
        );
        check::<ExtMap>(
            " 65536/sendonly PRIVATE_URI",
            "id",
            "65536",
            "extmap.id",
            "rfc8285.rs",
            IntErrorKind::PosOverflow,
        );
        check::<Candidate>(
            "1 1 udp PRIVATE_ID host 9 typ host",
            "priority",
            "PRIVATE_ID",
            "candidate.priority",
            "rfc8445.rs",
            IntErrorKind::InvalidDigit,
        );
        check::<Candidate>(
            "1 1 udp 1 host 9 typ srflx rport PRIVATE_ID",
            "rel_port",
            "PRIVATE_ID",
            "candidate.rport",
            "rfc8445.rs",
            IntErrorKind::InvalidDigit,
        );
    }

    #[test]
    fn extension_errors_identify_the_field_without_echoing_the_value() {
        for (errors, field) in [
            (
                rejected::<Msid>("user PRIVATE/TRACK", "appdata", "PRIVATE/TRACK"),
                "msid.appdata",
            ),
            (
                rejected::<Msid>("user track PRIVATE_EXTRA", "extra", "PRIVATE_EXTRA"),
                "msid.extra",
            ),
            (
                rejected::<Rid>("PRIVATE_RID PRIVATE_DIR", "direction", "PRIVATE_DIR"),
                "rid.direction",
            ),
            (
                rejected::<Rid>("h  SeNd pt=96", "direction", "SeNd"),
                "rid.direction",
            ),
            (
                rejected::<Rid>("h RECV", "direction", "RECV"),
                "rid.direction",
            ),
            (
                rejected::<Simulcast>("SEND h", "direction", "SEND"),
                "simulcast.direction",
            ),
            (
                rejected::<Simulcast>("send h  ReCv q", "direction", "ReCv"),
                "simulcast.direction",
            ),
            (
                rejected::<Simulcast>(
                    "recv f send rid=q;~PRIVATE/RID",
                    "send",
                    "rid=q;~PRIVATE/RID",
                ),
                "simulcast.rid",
            ),
            (
                rejected::<Simulcast>("send q send PRIVATE_ID", "direction", "send"),
                "simulcast.duplicate_send",
            ),
            (
                rejected::<Simulcast>("recv q recv PRIVATE_ID", "direction", "recv"),
                "simulcast.duplicate_recv",
            ),
        ] {
            assert!(
                errors.into_iter().all(
                    |e| matches!(e, SDPError::InvalidAttributeExtension(name) if name == field)
                )
            );
        }
        for (errors, field) in [
            (rejected::<Group>("   ", "semantics", ""), "group.semantics"),
            (
                rejected::<RtcpFb>("PRIVATE_PT  ", "fb_type", ""),
                "rtcp-fb.fb_type",
            ),
            (
                rejected::<Fingerprint>("PRIVATE_FINGERPRINT", "value", ""),
                "fingerprint.value",
            ),
            (rejected::<ExtMap>("PRIVATE_ID", "uri", ""), "extmap.uri"),
        ] {
            assert!(
                errors
                    .into_iter()
                    .all(|e| matches!(e, SDPError::MissingAttributeValue(name) if name == field))
            );
        }
        for (error, field) in [
            (
                "PRIVATE_ROLE".parse::<SetupRole>().unwrap_err(),
                "setup.role",
            ),
            (
                Setup::try_from_attr(&attribute::<Setup>("PRIVATE_ROLE")).unwrap_err(),
                "setup.role",
            ),
            (
                "PRIVATE_DIRECTION".parse::<RidDirection>().unwrap_err(),
                "rid.direction",
            ),
            (
                MsidSemantic::try_from_attr(&attribute::<MsidSemantic>("WMS PRIVATE/ID"))
                    .unwrap_err(),
                "msid-semantic.stream",
            ),
        ] {
            assert!(matches!(error, SDPError::InvalidAttributeExtension(name) if name == field));
            assert!(!format!("{error:?} {error}").contains("PRIVATE"));
        }
    }

    #[test]
    fn whitespace_is_not_an_ice_or_media_identifier() {
        fn check<T: SdpAttributeExtension>() {
            for raw in ["", " ", "\t"] {
                assert!(matches!(
                    T::try_from_attr(&attribute::<T>(raw)),
                    Err(SDPError::MissingAttributeValue(_))
                ));
            }
        }
        check::<Mid>();
        check::<IceUfrag>();
        check::<IcePwd>();
    }

    #[test]
    fn extension_inspection_preserves_accepted_wire_forms() {
        fn accepted<T>(raw: &str) -> T
        where
            T: TextInspect<Error = SDPError>
                + FromStr<Err = SDPError>
                + SdpAttributeExtension
                + Debug
                + PartialEq,
        {
            let report = T::inspect_text(raw);
            let value = raw.parse::<T>().unwrap();
            assert_eq!(report.parsed.unwrap(), value);
            assert_eq!(T::try_from_attr(&attribute::<T>(raw)).unwrap(), value);
            assert!(report.tree.diagnostics.is_empty());
            value
        }
        assert_eq!(
            accepted::<RtcpFb>("* nack   pli  fast").param.as_deref(),
            Some("pli fast")
        );
        assert_eq!(
            accepted::<Fingerprint>(" SHA-256  aa:Bb "),
            Fingerprint::sha256("AA:BB")
        );
        assert_eq!(accepted::<Ssrc>("7 cname:camera"), Ssrc::cname(7, "camera"));
        assert_eq!(accepted::<SsrcGroup>("custom 7 8").ssrcs, [7, 8]);
        let ext = accepted::<ExtMap>("65535/recvonly urn:test ignored");
        assert_eq!((ext.id, ext.uri.as_str()), (65535, "urn:test"));
        assert!(accepted::<Group>("BUNDLE").mids.is_empty());
        assert_eq!(accepted::<Msid>("- t"), Msid::no_stream("t"));
        let rid = accepted::<Rid>("h  send max-br=unknown");
        assert_eq!(rid.direction, RidDirection::Send);
        assert_eq!(rid.max_br(), None);
        let sim = accepted::<Simulcast>(" send  rid=f;~h recv q ");
        assert!(sim.send[1].alternatives[0].paused);
        assert_eq!(sim.recv.len(), 1);
    }

    #[test]
    fn case_matching_follows_the_attribute_grammar_and_keeps_source_tokens() {
        use wire_codec::{SyntaxTree, SyntaxValue, ValueKey};

        let check =
            |tree: &SyntaxTree, source: &str, path: &str, raw: &str, key: Option<&'static str>| {
                let field = tree.find_by_path(path).unwrap();
                assert_eq!(&source[field.span.byte_range()], raw);
                assert!(matches!(&field.value, SyntaxValue::Text(value) if value == raw));
                assert_eq!(
                    field.value_info().map(|row| row.key),
                    key.map(ValueKey::Text)
                );
            };
        let input = "f 1 TcP 123 192.0.2.1 9 typ HoSt tcptype AcTiVe";
        let report = Candidate::inspect_text(input);
        assert_eq!(report.parsed.unwrap(), input.parse().unwrap());
        for (path, raw, key) in [
            ("transport", "TcP", "TCP"),
            ("candidate_type", "HoSt", "host"),
            ("tcp_type", "AcTiVe", "active"),
        ] {
            check(&report.tree, input, path, raw, Some(key));
        }
        let input = "f 1 Future 123 192.0.2.1 9 typ HoSt2";
        let report = Candidate::inspect_text(input);
        assert!(report.parsed.is_ok());
        check(&report.tree, input, "transport", "Future", None);
        check(&report.tree, input, "candidate_type", "HoSt2", None);

        let input = "SHA-256 AA:BB";
        let report = Fingerprint::inspect_text(input);
        assert_eq!(report.parsed.unwrap().hash_func, "sha-256");
        check(&report.tree, input, "hash_func", "SHA-256", Some("sha-256"));

        let input = "7/SeNdOnLy urn:ietf:params:rtp-hdrext:sdes:mid";
        let report = ExtMap::inspect_text(input);
        assert_eq!(report.parsed.unwrap(), input.parse().unwrap());
        check(
            &report.tree,
            input,
            "direction",
            "SeNdOnLy",
            Some("sendonly"),
        );
        for (raw, key) in [("ls", "LS"), ("fId", "FID"), ("bUnDlE", "BUNDLE")] {
            let input = format!("{raw} A b");
            let report = Group::inspect_text(&input);
            let parsed = report.parsed.unwrap();
            assert_eq!(parsed, input.parse().unwrap());
            assert_eq!(parsed.semantics, raw);
            assert_eq!(parsed.mids, ["A", "b"]);
            check(&report.tree, &input, "semantics", raw, Some(key));
        }

        // RFC 8851 §10 and RFC 8853 §5.1 use case-sensitive ABNF literals.
        for (rid, simulcast, key) in [("h send", "send h", "send"), ("h recv", "recv h", "recv")] {
            let report = Rid::inspect_text(rid);
            assert_eq!(report.parsed.unwrap(), rid.parse().unwrap());
            check(&report.tree, rid, "direction", key, Some(key));
            let report = Simulcast::inspect_text(simulcast);
            assert_eq!(report.parsed.unwrap(), simulcast.parse().unwrap());
            check(&report.tree, simulcast, "direction", key, Some(key));
        }
        let input = "h SeNd";
        let report = Rid::inspect_text(input);
        assert!(report.parsed.is_err());
        check(&report.tree, input, "direction", "SeNd", None);
        let input = "SeNd h";
        let report = Simulcast::inspect_text(input);
        assert!(report.parsed.is_err());
        check(&report.tree, input, "direction", "SeNd", None);
    }

    #[test]
    fn full_sdp_preserves_case_and_offsets_in_delegated_webrtc_attributes() {
        use super::rfc8841::WebRtcSdpInspector;
        use wire_codec::{TextInspectWith, ValueKey};

        let raw = concat!(
            "v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n",
            "a=group:fId V R\r\n",
            "m=video 9 RTP/AVPF 96\r\nc=IN IP4 0.0.0.0\r\na=mid:V\r\n",
            "a=extmap:7/SeNdOnLy urn:ietf:params:rtp-hdrext:sdes:mid\r\n",
            "a=rtcp-fb:96 TrAnSpOrT-Cc\r\n",
            "m=video 9 RTP/AVPF 97\r\nc=IN IP4 0.0.0.0\r\na=mid:R\r\n",
        );
        let report = Sdp::inspect_text_with(raw, &WebRtcSdpInspector);
        for sdp in [Sdp::parse(raw).unwrap(), report.parsed.unwrap()] {
            assert_eq!(sdp.get_extension_attr::<Group>().unwrap().semantics, "fId");
            let video = &sdp.media_description[0];
            assert_eq!(
                video
                    .get_extension_attr::<ExtMap>()
                    .unwrap()
                    .direction
                    .as_deref(),
                Some("SeNdOnLy")
            );
            assert_eq!(
                video.get_extension_attr::<RtcpFb>().unwrap().fb_type,
                "TrAnSpOrT-Cc"
            );
        }
        for (path, token, canonical) in [
            ("sdp_group.semantics", "fId", "FID"),
            ("sdp_extmap.direction", "SeNdOnLy", "sendonly"),
            ("sdp_rtcp_fb.fb_type", "TrAnSpOrT-Cc", "transport-cc"),
        ] {
            let field = report.tree.find_by_path(path).unwrap();
            assert_eq!(&raw[field.span.byte_range()], token);
            assert_eq!(
                report.tree.node_at_bit(field.span.start),
                BitHit::Node(field.id)
            );
            assert_eq!(field.value_info().unwrap().key, ValueKey::Text(canonical));
        }
    }

    #[test]
    fn feedback_and_extmap_sources_belong_to_the_selected_value() {
        use super::rfc8285::{
            EXTMAP_URI_ABS_SEND_TIME, EXTMAP_URI_MID, EXTMAP_URI_TRANSPORT_WIDE_CC,
        };
        use wire_codec::{RefOrigin, RefRole, SyntaxNode, ValueKey, ValueStatus};

        let check = |node: &SyntaxNode, token, refs: &[wire_codec::SpecRef]| {
            let row = node.value_info().unwrap();
            assert_eq!(row.key, ValueKey::Text(token));
            assert_eq!(row.status, ValueStatus::Private);
            assert_eq!(row.refs, refs);
            assert_eq!(
                node.semantics()
                    .sources()
                    .filter(|(origin, _)| matches!(origin, RefOrigin::Value | RefOrigin::Table))
                    .collect::<Vec<_>>(),
                refs.iter()
                    .map(|r| (RefOrigin::Value, r))
                    .collect::<Vec<_>>()
            );
            assert!(
                !node
                    .semantics()
                    .refs()
                    .any(|r| r.spec.publisher == wire_codec::Publisher::Iana)
            );
        };
        for (raw, canonical, name, draft, clause) in [
            (
                "goog-remb",
                "goog-remb",
                "kRtcpFbParamRemb",
                &media_standards::REMB_03,
                "2.1",
            ),
            (
                "TrAnSpOrT-Cc",
                "transport-cc",
                "kRtcpFbParamTransportCc",
                &media_standards::TWCC_01,
                "3",
            ),
        ] {
            let input = format!("96 {raw}");
            let report = RtcpFb::inspect_text(&input);
            assert_eq!(report.parsed.unwrap(), input.parse().unwrap());
            let node = report.tree.find_by_path("fb_type").unwrap();
            assert_eq!(&input[node.span.byte_range()], raw);
            check(
                node,
                canonical,
                &[
                    media_standards::WEBRTC_MEDIA_CONSTANTS
                        .reference(RefRole::ValueTable, Some(name)),
                    draft.reference(RefRole::Semantics, Some(clause)),
                ],
            );
        }
        let registered = RtcpFb::inspect_text("* nack pli");
        let nack = registered.tree.find_by_path("fb_type").unwrap();
        assert_eq!(
            nack.value_info().unwrap().refs,
            &[media_standards::IANA_SDP_PARAMETERS.reference(RefRole::ValueTable, None),]
        );
        assert!(
            nack.semantics()
                .refs()
                .all(|r| r.spec == &media_standards::IANA_SDP_PARAMETERS
                    || r.spec == &media_standards::RFC4585)
        );

        let abs = ExtMap::inspect_text(&format!("2 {EXTMAP_URI_ABS_SEND_TIME}"));
        check(
            abs.tree.find_by_path("uri").unwrap(),
            EXTMAP_URI_ABS_SEND_TIME,
            &[media_standards::WEBRTC_ABS_SEND_TIME.reference(RefRole::ValueTable, None)],
        );
        let twcc = ExtMap::inspect_text(&format!("3 {EXTMAP_URI_TRANSPORT_WIDE_CC}"));
        check(
            twcc.tree.find_by_path("uri").unwrap(),
            EXTMAP_URI_TRANSPORT_WIDE_CC,
            &[
                media_standards::WEBRTC_RTP_PARAMETERS
                    .reference(RefRole::ValueTable, Some("kTransportSequenceNumberUri")),
                media_standards::TWCC_01.reference(RefRole::Semantics, Some("2.1")),
            ],
        );
        let mid = ExtMap::inspect_text(&format!("4 {EXTMAP_URI_MID}"));
        assert_eq!(
            mid.tree
                .find_by_path("uri")
                .unwrap()
                .value_info()
                .unwrap()
                .refs,
            &[media_standards::RFC8843.reference(RefRole::ValueTable, None),]
        );
        // URI components do not acquire the case-folding of their direction qualifier.
        let custom =
            ExtMap::inspect_text(&format!("5 {}", EXTMAP_URI_ABS_SEND_TIME.to_uppercase()));
        assert!(
            custom
                .tree
                .find_by_path("uri")
                .unwrap()
                .value_info()
                .is_none()
        );
    }

    #[test]
    fn extension_tables_match_the_raw_text_and_preserve_unknown_tokens() {
        use wire_codec::{SyntaxValue, ValueDomain, ValueKey, ValueStatus};

        let ice = Candidate::inspect_text("f 1 TCP 123 192.0.2.1 9 typ host tcptype active");
        assert_eq!(ice.parsed.unwrap().port, 9);
        let component = ice.tree.find_by_path("component").unwrap();
        assert_eq!(component.value, SyntaxValue::UInt(1));
        assert_eq!(component.value_info().unwrap().key, ValueKey::Exact(1));
        for (token, code, meaning) in [("02", 2, Some(ValueKey::Exact(2))), ("256", 256, None)] {
            let raw = format!("f {token} UDP 123 192.0.2.1 9 typ host");
            let report = Candidate::inspect_text(&raw);
            assert_eq!(report.parsed.unwrap().component.as_u16(), code);
            let node = report.tree.find_by_path("component").unwrap();
            assert_eq!(node.span.byte_range(), 2..2 + token.len());
            assert_eq!(node.value, SyntaxValue::UInt(code.into()));
            assert_eq!(node.value_info().map(|v| v.key), meaning);
        }
        for (path, raw) in [
            ("transport", "TCP"),
            ("candidate_type", "host"),
            ("tcp_type", "active"),
        ] {
            let field = ice.tree.find_by_path(path).unwrap();
            assert_eq!(field.value_info().unwrap().key, ValueKey::Text(raw));
        }
        let ext = ExtMap::inspect_text("7/sendonly urn:ietf:params:rtp-hdrext:sdes:mid");
        assert_eq!(ext.parsed.unwrap().id, 7);
        assert_eq!(
            ext.tree.find_by_path("id").unwrap().desc.semantics.domain,
            Some(ValueDomain::Negotiated)
        );
        assert_eq!(
            ext.tree
                .find_by_path("direction")
                .unwrap()
                .value_info()
                .unwrap()
                .label,
            "sendonly"
        );
        assert_eq!(
            ext.tree
                .find_by_path("uri")
                .unwrap()
                .value_info()
                .unwrap()
                .label,
            "Media Identification (mid)"
        );
        let fb = RtcpFb::inspect_text("* nack pli");
        assert_eq!(fb.parsed.unwrap().param.as_deref(), Some("pli"));
        assert_eq!(
            fb.tree
                .find_by_path("payload_type")
                .unwrap()
                .value_info()
                .unwrap()
                .label,
            "All payload types"
        );
        assert_eq!(
            fb.tree
                .find_by_path("fb_type")
                .unwrap()
                .value_info()
                .unwrap()
                .label,
            "nack"
        );
        assert_eq!(
            fb.tree.find_by_path("param").unwrap().desc.semantics.domain,
            Some(ValueDomain::Contextual)
        );
        let group = Group::inspect_text("FEC a b");
        assert_eq!(group.parsed.unwrap().mids, ["a", "b"]);
        assert_eq!(
            group
                .tree
                .find_by_path("semantics")
                .unwrap()
                .value_info()
                .unwrap()
                .status,
            ValueStatus::Deprecated
        );
        let custom = Group::inspect_text("unknown a");
        assert_eq!(custom.parsed.unwrap().semantics, "unknown");
        assert!(
            custom
                .tree
                .find_by_path("semantics")
                .unwrap()
                .value_info()
                .is_none()
        );
    }

    #[test]
    fn test_parse_realistic_webrtc_offer_sdp() {
        let raw_sdp = "\
v=0\r\n\
o=- 4611731400430051336 2 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0 1\r\n\
a=msid-semantic: WMS stream1\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96\r\n\
c=IN IP4 0.0.0.0\r\n\
a=mid:0\r\n\
a=sendonly\r\n\
a=rtcp-mux\r\n\
a=ice-ufrag:ufrag1234\r\n\
a=ice-pwd:supersecretpassword123456\r\n\
a=ice-options:trickle\r\n\
a=fingerprint:sha-256 AA:BB:CC:DD\r\n\
a=setup:actpass\r\n\
a=extmap:1 urn:ietf:params:rtp-hdrext:sdes:mid\r\n\
a=rtpmap:96 H264/90000\r\n\
a=rtcp-fb:96 nack\r\n\
a=rtcp-fb:96 nack pli\r\n\
a=ssrc:12345678 cname:obs-client\r\n\
a=msid:stream1 video0\r\n\
a=candidate:1 1 udp 2122260223 192.168.1.10 50000 typ host\r\n\
m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
c=IN IP4 0.0.0.0\r\n\
a=mid:1\r\n\
a=sendonly\r\n\
a=rtcp-mux\r\n\
a=rtpmap:111 opus/48000/2\r\n\
";
        let sdp = Sdp::parse(raw_sdp).unwrap();

        let group = sdp.get_extension_attr::<Group>().unwrap();
        assert!(group.is_bundle());
        assert_eq!(group.mids, vec!["0", "1"]);

        let video = &sdp.media_description[0];
        assert_eq!(
            video.get_extension_attr::<Mid>().unwrap(),
            Mid("0".to_owned())
        );
        assert!(video.get_extension_attr::<RtcpMux>().is_some());
        assert_eq!(
            video.get_extension_attr::<IceUfrag>().unwrap(),
            IceUfrag("ufrag1234".to_owned())
        );
        assert_eq!(
            video.get_extension_attr::<IcePwd>().unwrap(),
            IcePwd("supersecretpassword123456".to_owned())
        );
        assert_eq!(
            video.get_extension_attr::<IceOptions>().unwrap(),
            IceOptions(vec![IceOption::Trickle])
        );
        assert_eq!(
            video.get_extension_attr::<Fingerprint>().unwrap(),
            Fingerprint::sha256("AA:BB:CC:DD")
        );
        assert_eq!(
            video.get_extension_attr::<Setup>().unwrap(),
            Setup(SetupRole::Actpass)
        );
        assert_eq!(
            video.get_extension_attr::<ExtMap>().unwrap(),
            ExtMap::new(1, "urn:ietf:params:rtp-hdrext:sdes:mid")
        );

        let fbs = video.get_all_extension_attr::<RtcpFb>();
        assert_eq!(fbs, vec![RtcpFb::nack(96), RtcpFb::nack_pli(96)]);

        let ssrc = video.get_extension_attr::<Ssrc>().unwrap();
        assert_eq!(ssrc, Ssrc::cname(12345678, "obs-client"));

        let msid = video.get_extension_attr::<Msid>().unwrap();
        assert_eq!(msid.id, "stream1");
        assert_eq!(msid.appdata.as_deref(), Some("video0"));

        let cand = video.get_extension_attr::<Candidate>().unwrap();
        assert_eq!(
            cand.connection_address,
            CandidateAddress::Ip("192.168.1.10".parse().unwrap())
        );
        assert_eq!(cand.port, 50000);
        assert_eq!(cand.candidate_type, CandidateType::Host);
    }
}
