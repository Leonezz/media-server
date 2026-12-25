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
}
