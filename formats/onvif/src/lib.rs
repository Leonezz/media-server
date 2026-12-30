//! ONVIF WS-Discovery, SOAP 1.2, WS-Security UsernameToken, Media Profile S/T, and PTZ formats.

pub mod discovery;
pub mod errors;
pub mod soap;
pub mod ws_security;

pub use discovery::{
    ONVIF_XML_MAX_DEPTH, ProbeMatch, ProbeMatchesDocument, WS_DISCOVERY_MULTICAST_ADDR,
    WS_DISCOVERY_PORT,
};
pub use errors::{OnvifFormatError, OnvifFormatResult};
pub use soap::{
    DeviceInformation, MediaProfile, MediaProfileVersion, OnvifService, SoapResponseBody,
    SoapResponseEnvelope, StreamUri, body_continuous_move, body_get_device_information,
    body_get_profiles, body_get_services, body_get_stream_uri, body_goto_preset, body_ptz_stop,
    build_soap_request,
};
pub use ws_security::UsernameToken;

#[cfg(test)]
mod tests {
    use super::*;
    use wire_codec::TextInspect;

    #[test]
    fn ws_security_digest_redacts_secrets_and_verifies() {
        let tok =
            UsernameToken::new_digest("admin", "s3cr3t!", b"nonce123", "2026-01-01T00:00:00Z");
        assert!(tok.verify_password("s3cr3t!").unwrap());
        assert!(!tok.verify_password("wrong").unwrap());
        let dbg = format!("{tok:?}");
        assert!(!dbg.contains("s3cr3t!"));
        assert!(!dbg.contains(tok.password_digest_b64()));
        assert!(!dbg.contains(tok.nonce_b64()));
    }

    #[test]
    fn ws_discovery_probe_and_matches_roundtrip() {
        let probe = ProbeMatchesDocument::build_probe_xml("urn:uuid:abc-123").unwrap();
        assert!(probe.contains("urn:uuid:abc-123"));
        let doc = ProbeMatchesDocument {
            relates_to: Some("urn:uuid:abc-123".to_owned()),
            matches: vec![ProbeMatch {
                endpoint_address: "urn:uuid:dev-1".to_owned(),
                types: vec!["dn:NetworkVideoTransmitter".to_owned()],
                scopes: vec!["onvif://www.onvif.org/Profile/Streaming".to_owned()],
                xaddrs: vec!["http://127.0.0.1:8000/onvif/device_service".to_owned()],
            }],
        };
        let xml = doc.to_xml("urn:uuid:resp-1").unwrap();
        let report = ProbeMatchesDocument::inspect_text(&xml);
        assert_eq!(report.parsed.unwrap(), doc);
    }

    #[test]
    fn soap_profiles_stream_uri_and_fault_parsing() {
        let profiles_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope" xmlns:tr2="http://www.onvif.org/ver20/media/wsdl">
  <s:Body>
    <tr2:GetProfilesResponse>
      <tr2:Profiles token="main_t">
        <tr2:Name>Main</tr2:Name>
        <tr2:Configurations>
          <tr2:VideoEncoder><tr2:Encoding>H264</tr2:Encoding></tr2:VideoEncoder>
          <tr2:AudioEncoder><tr2:Encoding>AAC</tr2:Encoding></tr2:AudioEncoder>
        </tr2:Configurations>
      </tr2:Profiles>
    </tr2:GetProfilesResponse>
  </s:Body>
</s:Envelope>"#;
        let parsed = SoapResponseEnvelope::parse(profiles_xml).unwrap();
        match parsed.body {
            SoapResponseBody::Profiles(ps) => {
                assert_eq!(ps.len(), 1);
                assert_eq!(ps[0].token, "main_t");
                assert_eq!(ps[0].version, MediaProfileVersion::ProfileT);
                assert_eq!(ps[0].video_encoding.as_deref(), Some("H264"));
            }
            other => panic!("unexpected body: {other:?}"),
        }

        let fault_xml = r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope"><s:Body><s:Fault><s:Code><s:Value>s:Sender</s:Value><s:Subcode><s:Value>ter:NotAuthorized</s:Value></s:Subcode></s:Code><s:Reason><s:Text>bad auth</s:Text></s:Reason></s:Fault></s:Body></s:Envelope>"#;
        assert!(matches!(
            SoapResponseEnvelope::parse(fault_xml),
            Err(OnvifFormatError::SoapFault { ref code, .. }) if code == "s:Sender"
        ));
    }

    #[test]
    fn ws_discovery_inspect_tree_spans_and_error_node() {
        let doc = ProbeMatchesDocument {
            relates_to: Some("urn:uuid:abc-123".to_owned()),
            matches: vec![ProbeMatch {
                endpoint_address: "urn:uuid:dev-1".to_owned(),
                types: vec!["dn:NetworkVideoTransmitter".to_owned()],
                scopes: vec!["onvif://www.onvif.org/Profile/T".to_owned()],
                xaddrs: vec!["http://127.0.0.1:8000/onvif/device_service".to_owned()],
            }],
        };
        let xml = doc.to_xml("urn:uuid:resp-1").unwrap();
        let report = ProbeMatchesDocument::inspect_text(&xml);
        assert!(report.parsed.is_ok());
        assert!(!report.tree.nodes.is_empty());
        let root_id = report.tree.root().expect("root node").id;
        let root_children: Vec<_> = report
            .tree
            .nodes
            .iter()
            .filter(|n| n.parent == Some(root_id))
            .collect();
        assert!(!root_children.is_empty());
        for child in &root_children {
            assert!(child.span.end.byte as usize <= xml.len());
            assert!(child.span.start.byte <= child.span.end.byte);
        }
        assert!(matches!(
            report.tree.node_at_bit(wire_codec::BitPos::from_byte(
                root_children[0].span.start.byte as usize
            )),
            wire_codec::BitHit::Node(_)
        ));

        let bad_xml = "<Envelope><Body></Wrong></Envelope>";
        let bad_report = ProbeMatchesDocument::inspect_text(bad_xml);
        assert!(bad_report.parsed.is_err());
    }

    fn soap(body: &str) -> String {
        format!(
            "<Envelope><Header><Extension>PRIVATE</Extension></Header><Body>{body}</Body></Envelope>"
        )
    }

    #[test]
    fn media_namespace_and_self_closing_containers_preserve_the_following_profile() {
        for (op, ns, version) in [
            (
                "alias:GetProfilesResponse",
                "xmlns:alias=\"http://www.onvif.org/ver20/media/wsdl\"",
                MediaProfileVersion::ProfileT,
            ),
            (
                "GetProfilesResponse",
                "xmlns=\"http://www.onvif.org/ver20/media/wsdl\"",
                MediaProfileVersion::ProfileT,
            ),
            (
                "tr2:GetProfilesResponse",
                "xmlns:tr2=\"http://www.onvif.org/ver10/media/wsdl\"",
                MediaProfileVersion::ProfileS,
            ),
        ] {
            let (empty, encoders) = match version {
                MediaProfileVersion::ProfileS => (
                    "<VideoEncoderConfiguration/><AudioEncoderConfiguration/>",
                    "<VideoEncoderConfiguration><Encoding>H264</Encoding></VideoEncoderConfiguration><AudioEncoderConfiguration><Encoding>AAC</Encoding></AudioEncoderConfiguration>",
                ),
                MediaProfileVersion::ProfileT => (
                    "<Configurations><VideoEncoder/><AudioEncoder/></Configurations>",
                    "<Configurations><VideoEncoder><Encoding>H264</Encoding></VideoEncoder><AudioEncoder><Encoding>AAC</Encoding></AudioEncoder></Configurations>",
                ),
            };
            let xml = soap(&format!(
                r#"<{op} {ns}><Profiles/><Profiles>{empty}</Profiles><Profiles token="PRIVATE&amp;一"><Name>一&amp;二</Name>{encoders}</Profiles></{op}>"#
            ));
            let report = SoapResponseEnvelope::inspect_text(&xml);
            let parsed = report.parsed.unwrap();
            assert_eq!(SoapResponseEnvelope::parse(&xml).unwrap(), parsed);
            let SoapResponseBody::Profiles(items) = parsed.body else {
                panic!()
            };
            assert_eq!(items.len(), 3);
            assert!(items[1].video_encoding.is_none() && items[1].audio_encoding.is_none());
            assert_eq!(items[2].version, version);
            assert_eq!(items[2].token, "PRIVATE&一");
            assert_eq!(items[2].name, "一&二");
            assert_eq!(items[2].audio_encoding.as_deref(), Some("AAC"));
            assert_eq!(items[2].video_encoding.as_deref(), Some("H264"));
            for (field, text) in [
                ("token", "PRIVATE&amp;一"),
                ("name", "一&amp;二"),
                ("audio_encoding", "AAC"),
                ("video_encoding", "H264"),
            ] {
                let node = report
                    .tree
                    .find_by_path(&format!("envelope.body.item[2].{field}"))
                    .unwrap();
                assert_eq!(&xml[node.span.byte_range()], text);
                assert_eq!(node.role(), wire_codec::FieldRole::Stored);
                assert_eq!(
                    report.tree.node_at_bit(node.span.start),
                    wire_codec::BitHit::Node(node.id)
                );
            }
            assert!(!format!("{:?} {:?}", items, report.tree).contains("PRIVATE"));
        }
    }

    #[test]
    fn profile_code_tables_use_xml_values_without_losing_source_spans() {
        use wire_codec::{InspectLabel, ValueKey};

        for (video, decoded, known) in [
            ("H26&#52;", "H264", Some("H264")),
            ("MPV4-ES", "MPV4-ES", Some("MPV4-ES")),
            ("vendor-codec", "vendor-codec", None),
        ] {
            let xml = soap(&format!(
                r#"<m:GetProfilesResponse xmlns:m="http://www.onvif.org/ver20/media/wsdl">
                   <Profiles><Configurations>
                   <VideoEncoder><Encoding>{video}</Encoding></VideoEncoder>
                   <AudioEncoder><Encoding>mpeg4-generic</Encoding></AudioEncoder>
                   </Configurations></Profiles></m:GetProfilesResponse>"#
            ));
            let report = SoapResponseEnvelope::inspect_text(&xml);
            let parsed = report.parsed.unwrap();
            assert_eq!(SoapResponseEnvelope::parse(&xml).unwrap(), parsed);
            let SoapResponseBody::Profiles(profiles) = parsed.body else {
                panic!()
            };
            assert_eq!(profiles[0].video_encoding.as_deref(), Some(decoded));
            let field = |path| report.tree.find_by_path(path).unwrap();
            let version = field("profile_version");
            assert_eq!(
                version.value_info(),
                MediaProfileVersion::ProfileT.value_info()
            );
            assert_eq!(
                version.value_info().unwrap().key,
                ValueKey::Text("Profile T")
            );
            let encoding = field("video_encoding");
            assert_eq!(&xml[encoding.span.byte_range()], video);
            assert_eq!(
                encoding.value_info().map(|v| v.key),
                known.map(ValueKey::Text)
            );
            assert_eq!(
                field("audio_encoding").value_info().unwrap().key,
                ValueKey::Text("mpeg4-generic")
            );
        }
    }

    #[test]
    fn media_profile_ignores_foreign_names_and_wrong_encoder_containers() {
        let ns = r#"xmlns:one="http://www.onvif.org/ver10/media/wsdl" xmlns:two="http://www.onvif.org/ver20/media/wsdl" xmlns:t="http://www.onvif.org/ver10/schema" xmlns:v="urn:vendor""#;
        for (service, version, fields) in [
            (
                "two",
                MediaProfileVersion::ProfileT,
                r#"
                <two:Name>Main</two:Name>
                <two:Configurations>
                    <v:VideoEncoderConfiguration>PRIVATE</v:VideoEncoderConfiguration>
                    <two:VideoEncoderConfiguration>PRIVATE</two:VideoEncoderConfiguration>
                    <two:VideoEncoder><t:Encoding>H265</t:Encoding><v:Encoding>PRIVATE</v:Encoding></two:VideoEncoder>
                    <two:AudioEncoder><t:Encoding>AAC</t:Encoding></two:AudioEncoder>
                    <two:VideoEncoder xmlns:two="urn:vendor">PRIVATE</two:VideoEncoder>
                </two:Configurations>
                <two:VideoEncoder>PRIVATE</two:VideoEncoder>
                <v:Configurations><two:AudioEncoder><t:Encoding>PRIVATE</t:Encoding></two:AudioEncoder></v:Configurations>"#,
            ),
            (
                "one",
                MediaProfileVersion::ProfileS,
                r#"
                <t:Name>Main</t:Name>
                <t:VideoEncoderConfiguration><t:Encoding>H265</t:Encoding><v:Encoding>PRIVATE</v:Encoding></t:VideoEncoderConfiguration>
                <t:AudioEncoderConfiguration><t:Encoding>AAC</t:Encoding></t:AudioEncoderConfiguration>
                <v:VideoEncoderConfiguration>PRIVATE</v:VideoEncoderConfiguration>
                <t:VideoEncoder>PRIVATE</t:VideoEncoder>
                <two:Configurations><two:AudioEncoder><t:Encoding>PRIVATE</t:Encoding></two:AudioEncoder></two:Configurations>"#,
            ),
        ] {
            let xml = soap(&format!(
                r#"<{service}:GetProfilesResponse {ns}>
                <v:Profiles token="PRIVATE"/>
                <{service}:Profiles token="p">{fields}<v:Name>PRIVATE</v:Name></{service}:Profiles>
            </{service}:GetProfilesResponse>"#
            ));
            let report = SoapResponseEnvelope::inspect_text(&xml);
            let parsed = report.parsed.unwrap();
            assert_eq!(SoapResponseEnvelope::parse(&xml).unwrap(), parsed);
            let SoapResponseBody::Profiles(items) = parsed.body else {
                panic!()
            };
            assert_eq!(items.len(), 1);
            let profile = &items[0];
            assert_eq!(profile.version, version);
            assert_eq!(profile.token, "p");
            assert_eq!(profile.name, "Main");
            assert_eq!(profile.video_encoding.as_deref(), Some("H265"));
            assert_eq!(profile.audio_encoding.as_deref(), Some("AAC"));
            for (field, value) in [
                ("name", "Main"),
                ("video_encoding", "H265"),
                ("audio_encoding", "AAC"),
            ] {
                let node = report
                    .tree
                    .find_by_path(&format!("envelope.body.item[0].{field}"))
                    .unwrap();
                assert_eq!(&xml[node.span.byte_range()], value);
                assert_eq!(
                    report.tree.node_at_bit(node.span.start),
                    wire_codec::BitHit::Node(node.id)
                );
            }
            assert!(!format!("{:?}", report.tree).contains("PRIVATE"));
        }
    }

    #[test]
    fn multilingual_fault_reason_and_its_span_select_the_same_text() {
        for (first, expected) in [("Busy", "Busy"), ("&#x5FD9;", "忙"), ("", "")] {
            let xml = soap(&format!(
                r#"<Fault><Code><Value>Sender</Value></Code><Reason><Text xml:lang="en">{first}</Text><Text xml:lang="zh">忙</Text><Text xml:lang="fr">PRIVATE</Text></Reason></Fault>"#
            ));
            let report = SoapResponseEnvelope::inspect_text(&xml);
            for err in [
                report.parsed.unwrap_err(),
                SoapResponseEnvelope::parse(&xml).unwrap_err(),
            ] {
                let OnvifFormatError::SoapFault { reason, .. } = err else {
                    panic!()
                };
                assert_eq!(reason, expected);
            }
            let node = report.tree.find_by_path("fault.reason").unwrap();
            assert_eq!(&xml[node.span.byte_range()], first);
            for (i, value) in ["忙", "PRIVATE"].iter().enumerate() {
                let translation = report
                    .tree
                    .find_by_path(&format!("fault.translation[{i}].reason"))
                    .unwrap();
                assert_eq!(&xml[translation.span.byte_range()], *value);
                assert_eq!(
                    report.tree.node_at_bit(translation.span.start),
                    wire_codec::BitHit::Node(translation.id)
                );
            }
            if !first.is_empty() {
                assert_eq!(
                    report.tree.node_at_bit(node.span.start),
                    wire_codec::BitHit::Node(node.id)
                );
            }
            assert!(!format!("{:?}", report.tree).contains("PRIVATE"));
        }
    }

    #[test]
    fn xml_fields_use_original_text_and_pin_numeric_errors() {
        let xml = soap(
            "<GetDeviceInformationResponse><Manufacturer/><Model>同名</Model><FirmwareVersion>同名</FirmwareVersion><SerialNumber>PRIVATE</SerialNumber><HardwareId>PRIVATE</HardwareId></GetDeviceInformationResponse>",
        );
        let report = SoapResponseEnvelope::inspect_text(&xml);
        let SoapResponseBody::DeviceInformation(info) = report.parsed.unwrap().body else {
            panic!()
        };
        assert!(info.manufacturer.is_empty());
        assert_eq!(info.model, "同名");
        let model = report.tree.find_by_path("model").unwrap();
        let firmware = report.tree.find_by_path("firmware_version").unwrap();
        assert!(model.span.end <= firmware.span.start);
        assert_eq!(&xml[firmware.span.byte_range()], "同名");
        assert!(!format!("{:?} {:?}", report.tree, info).contains("PRIVATE"));

        let services = "<GetServicesResponse><Service><Namespace>ns</Namespace><XAddr>http://camera/?token=PRIVATE</XAddr><Version><Major>&#50;</Major><Minor>4</Minor></Version></Service></GetServicesResponse>";
        let xml = soap(services);
        let report = SoapResponseEnvelope::inspect_text(&xml);
        let SoapResponseBody::Services(data) = report.parsed.unwrap().body else {
            panic!()
        };
        assert_eq!(data[0].version_major, Some(2));
        assert_eq!(data[0].version_minor, Some(4));
        let node = report.tree.find_by_path("version_major").unwrap();
        assert_eq!(&xml[node.span.byte_range()], "&#50;");
        assert_eq!(node.value, wire_codec::SyntaxValue::UInt(2));
        assert!(!format!("{:?} {:?}", data, report.tree).contains("PRIVATE"));
        let invalid = xml.replace("<Minor>4", "<Minor>bad");
        let report = SoapResponseEnvelope::inspect_text(&invalid);
        assert!(report.parsed.is_err() && SoapResponseEnvelope::parse(&invalid).is_err());
        let node = report.tree.find_by_path("version_minor").unwrap();
        assert_eq!(&invalid[node.span.byte_range()], "bad");
        assert_eq!(node.status, wire_codec::NodeStatus::Invalid);
    }

    #[test]
    fn faults_and_stream_uris_retain_structure_without_copying_secrets() {
        for uri in [
            "<Uri>rtsp://u:PRIVATE@cam</Uri>",
            "<MediaUri><Uri>rtsp://u:PRIVATE@cam</Uri></MediaUri>",
        ] {
            let xml = soap(&format!(
                "<GetStreamUriResponse>{uri}</GetStreamUriResponse>"
            ));
            let report = SoapResponseEnvelope::inspect_text(&xml);
            let parsed = report.parsed.unwrap();
            assert!(!format!("{:?} {:?}", parsed, report.tree).contains("PRIVATE"));
            let SoapResponseBody::StreamUri(data) = parsed.body else {
                panic!()
            };
            assert_eq!(data.uri, "rtsp://u:PRIVATE@cam");
            let node = report.tree.find_by_path("uri").unwrap();
            assert_eq!(&xml[node.span.byte_range()], data.uri);
        }
        let xml = soap(
            "<Fault><Code><Value>Sender</Value><Subcode><Value>ter:NotAuthorized</Value></Subcode></Code><Reason><Text>PRIVATE</Text></Reason></Fault>",
        );
        let report = SoapResponseEnvelope::inspect_text(&xml);
        let err = report.parsed.unwrap_err();
        assert!(!format!("{err} {err:?} {:?}", report.tree).contains("PRIVATE"));
        let OnvifFormatError::SoapFault {
            code,
            subcode,
            reason,
        } = err
        else {
            panic!("expected a SOAP fault");
        };
        assert_eq!(code, "Sender");
        assert_eq!(subcode.as_deref(), Some("ter:NotAuthorized"));
        assert_eq!(reason, "PRIVATE");
        // A complete fault is an application error even when its QName parsed successfully.
        let code = report.tree.find_by_path("fault.code").unwrap();
        assert_eq!(code.status, wire_codec::NodeStatus::Ok);
        assert_eq!(&xml[code.span.byte_range()], "Sender");
        assert_eq!(
            code.value,
            wire_codec::SyntaxValue::Text("[redacted]".into())
        );
        let table = code.desc.semantics.values.unwrap();
        assert_eq!(table.lookup_text("Sender").unwrap().label, "Sender");
        assert!(table.lookup_text("ter:NotAuthorized").is_none());
        assert!(code.value_info().is_none(), "the QName stays redacted");
        let subcode = report.tree.find_by_path("fault.subcode").unwrap();
        assert_eq!(
            subcode.desc.semantics.domain,
            Some(wire_codec::ValueDomain::Contextual)
        );
        let broken = soap(
            "<GetProfilesResponse><Profiles token='PRIVATE' token='second'/></GetProfilesResponse>",
        );
        let bad = SoapResponseEnvelope::inspect_text(&broken);
        assert!(bad.parsed.is_err());
        assert!(!format!("{:?}", bad.tree).contains("PRIVATE"));
    }

    #[test]
    fn discovery_tracks_each_match_and_keeps_extensions_opaque() {
        let xml = r#"<Envelope><Header><RelatesTo>req&amp;1</RelatesTo></Header><Body><ProbeMatches><ProbeMatch/><ProbeMatch><EndpointReference><Address>urn:uuid:one</Address></EndpointReference><Extra><!--PRIVATE--><Data/></Extra><Types>t1&#x20;t2</Types><Scopes/><XAddrs>http://a/PRIVATE http://b</XAddrs></ProbeMatch></ProbeMatches></Body></Envelope>"#;
        let report = ProbeMatchesDocument::inspect_text(xml);
        let parsed = report.parsed.unwrap();
        assert_eq!(parsed.relates_to.as_deref(), Some("req&1"));
        assert_eq!(parsed.matches.len(), 2);
        assert_eq!(parsed.matches[1].types, ["t1", "t2"]);
        assert_eq!(parsed.matches[1].xaddrs.len(), 2);
        assert!(parsed.matches[1].scopes.is_empty());
        let node = report
            .tree
            .find_by_path("envelope.probe_match[1].types")
            .unwrap();
        assert_eq!(&xml[node.span.byte_range()], "t1&#x20;t2");
        assert!(
            report
                .tree
                .find_by_path("probe_match[1].endpoint_address")
                .is_some()
        );
        assert!(!format!("{parsed:?} {:?}", report.tree).contains("PRIVATE"));
    }
}
