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
    SipCSeq, SipFrameStatus, SipHeader, SipMessage, SipMethod, SipStartLine, SipVia,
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
    fn tcp_framing_handles_split_and_oversized_content_length() {
        let msg = SipMessage::response(200, "OK")
            .with_header("Call-ID", "c1")
            .with_header("CSeq", "1 MESSAGE")
            .with_body("Application/MANSCDP+xml", "<Notify/>");
        let wire = msg.to_wire_string();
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
    }

    #[test]
    fn manscdp_ptz_and_gb28181_sdp_roundtrip() {
        let ptz = GbPtzCommand {
            address: 1,
            action: GbPtzAction::PanRight { speed: 0x20 },
        };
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
            "127.0.0.1",
            30_000,
            GbMediaTransport::TcpPassive,
            "0100000001",
            false,
        );
        let parsed = Gb28181Sdp::parse(&sdp.to_wire_string()).unwrap();
        assert_eq!(parsed.transport, GbMediaTransport::TcpPassive);
        assert_eq!(parsed.ssrc_u32().unwrap(), Some(100_000_001));
    }

    #[test]
    fn gb_device_id_validates_20_digits() {
        let id = GbDeviceId::try_new("34020000001320000001").unwrap();
        assert!(id.is_camera());
        assert_eq!(id.center_code(), "34020000");
        assert!(GbDeviceId::try_new("3402000000132").is_err());
        assert!(GbDeviceId::try_new("3402000000132000000A").is_err());
    }
}
