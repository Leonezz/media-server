#[cfg(test)]
mod tests {
    use crate::{
        consts::{status::RtspStatus, version::RtspVersion},
        header::RtspHeader,
        response::RtspResponse,
    };

    #[test]
    fn status_assignments_and_labels_follow_the_status_line_not_the_reason_phrase() {
        use wire_codec::{
            BitHit, InspectLabel, SyntaxValue, TextInspect, ValueKey, ValueStatus::*,
        };

        for (version, code, label, assignment, source) in [
            (
                "1.0",
                452,
                "Conference Not Found",
                Assigned,
                "RFC 2326 §11.3.3",
            ),
            ("2.0", 452, "reserved", Reserved, "RFC 7826 §17.4.16"),
            (
                "1.0",
                463,
                "Key Management Failure",
                Assigned,
                "RFC 4567 §3.2",
            ),
            (
                "2.0",
                463,
                "Destination Prohibited",
                Assigned,
                "RFC 7826 Table 4",
            ),
            ("1.0", 302, "Moved Temporarily", Assigned, "RFC 2326 §7.1.1"),
            ("2.0", 302, "Found", Assigned, "RFC 7826 Table 4"),
            ("1.0", 303, "See Other", Assigned, "RFC 2326 §7.1.1"),
            ("2.0", 303, "See Other", Forbidden, "RFC 7826 §17.3.4"),
            ("1.0", 402, "Payment Required", Reserved, "RFC 2068 §10.4.3"),
            ("2.0", 402, "Payment Required", Reserved, "RFC 7826 §17.4.3"),
            (
                "1.0",
                413,
                "Request Entity Too Large",
                Assigned,
                "RFC 2326 §7.1.1",
            ),
            (
                "2.0",
                413,
                "Request Message Body Too Large",
                Assigned,
                "RFC 7826 Table 4",
            ),
            (
                "1.0",
                414,
                "Request-URI Too Large",
                Assigned,
                "RFC 2326 §7.1.1",
            ),
            (
                "2.0",
                414,
                "Request-URI Too Long",
                Assigned,
                "RFC 7826 Table 4",
            ),
        ] {
            let input = format!("RTSP/{version} {code} arbitrary text\r\n\r\n");
            let report = RtspResponse::inspect_text(&input);
            let response = report.parsed.unwrap();
            assert_eq!(
                response.status(),
                RtspResponse::parse(&input).unwrap().status()
            );
            assert_eq!(
                response.status(),
                RtspResponse::parse_text(&input).unwrap().status()
            );
            assert_eq!(
                response.to_string(),
                format!("RTSP/{version} {code} {label}\r\n\r\n")
            );
            let status = report.tree.find_by_path("status_line.status").unwrap();
            assert_eq!(status.span.byte_range(), 9..12);
            assert_eq!(
                report.tree.node_at_bit(status.span.start),
                BitHit::Node(status.id)
            );
            assert_eq!(status.value, SyntaxValue::UInt(code));
            assert_eq!(status.meaning.as_deref(), Some(label));
            let row = status.value_info().unwrap();
            assert_eq!(row.key, ValueKey::Exact(code));
            assert_eq!((row.label, row.status), (label, assignment));
            assert!(status.semantics().refs().any(|r| r.citation() == source));
            assert_eq!(status.desc.key, RtspResponse::F.status.descriptor().key);
            let reason = report
                .tree
                .find_by_path("status_line.reason_phrase")
                .unwrap();
            assert_eq!(&input[reason.span.byte_range()], "arbitrary text");
        }
        for code in [302, 408, 413, 414, 452, 463, 464, 504] {
            let raw = RtspStatus::try_from(code).unwrap();
            assert!(raw.inspect_label().is_none());
            assert!(raw.value_info().is_none());
            assert_eq!(raw.to_string(), code.to_string());
            assert_eq!(<&str>::from(raw), code.to_string());
        }
        assert_eq!(RtspStatus::OK.to_string(), "200 OK");
        assert_eq!(<&str>::from(RtspStatus::OK), "OK");
        assert!(
            RtspResponse::F
                .status
                .descriptor()
                .semantics
                .values
                .is_none()
        );
    }

    #[test]
    fn version_specific_codes_do_not_leak_across_editions_or_change_acceptance() {
        use wire_codec::{NodeStatus, TextInspect, ValueStatus};

        // An unsupported but completely read number still has its own definition.
        for (code, label) in [
            (201, "Created"),
            (250, "Low on Storage Space"),
            (300, "Multiple Choices"),
            (411, "Length Required"),
        ] {
            for version in ["1.0", "2.0"] {
                let input = format!("RTSP/{version} {code} unused\r\n\r\n");
                let report = RtspResponse::inspect_text(&input);
                let plain = RtspResponse::parse(&input).unwrap_err();
                assert_eq!(report.parsed.unwrap_err().to_string(), plain.to_string());
                let field = report.tree.find_by_path("status_line.status").unwrap();
                assert_eq!(field.status, NodeStatus::Invalid);
                assert_eq!(
                    field.value_info().map(|v| v.label),
                    (version == "1.0").then_some(label)
                );
                assert_eq!(report.tree.diagnostics[0].node_id, field.id);
                assert!(field.meaning.is_none());
            }
        }
        for code in [464, 465, 466, 470, 471, 472, 553] {
            for version in ["1.0", "2.0"] {
                let input = format!("RTSP/{version} {code} unused\r\n\r\n");
                let report = RtspResponse::inspect_text(&input);
                assert_eq!(
                    report.parsed.unwrap().status(),
                    RtspResponse::parse(&input).unwrap().status()
                );
                let field = report.tree.find_by_path("status_line.status").unwrap();
                assert_eq!(
                    field.value_info().map(|v| v.status),
                    (version == "2.0").then_some(ValueStatus::Assigned)
                );
                assert_eq!(
                    field.meaning.as_deref(),
                    field.value_info().map(|v| v.label)
                );
            }
        }
        for version in ["1.1", "2.1"] {
            let input = format!("RTSP/{version} 452 Conference Not Found\r\n\r\n");
            let report = RtspResponse::inspect_text(&input);
            let response = report.parsed.unwrap();
            assert!(response.default_reason_phrase().is_none());
            assert_eq!(
                response.to_string(),
                format!("RTSP/{version} 452 Unknown Status\r\n\r\n")
            );
            let field = report.tree.find_by_path("status_line.status").unwrap();
            assert!(field.desc.semantics.values.is_none());
            assert!(field.value_info().is_none());
            assert!(field.meaning.is_none());
        }
    }

    #[test]
    fn checked_numbers_keep_unknown_status_and_distinguish_invalid_integers() {
        use wire_codec::{NodeStatus, SyntaxValue, TextInspect};
        for (token, value) in [
            ("777", SyntaxValue::UInt(777)),
            ("77", SyntaxValue::Text("77".into())),
            ("65536", SyntaxValue::Text("65536".into())),
            ("4x", SyntaxValue::Text("4x".into())),
        ] {
            let input = format!("RTSP/1.0 {token} PRIVATE\r\n\r\n");
            let report = RtspResponse::inspect_text(&input);
            let error = RtspResponse::parse(&input).unwrap_err();
            assert_eq!(
                RtspResponse::parse_text(&input).unwrap_err().to_string(),
                error.to_string()
            );
            assert_eq!(report.parsed.unwrap_err().to_string(), error.to_string());
            let node = report.tree.find_by_path("status_line.status").unwrap();
            assert_eq!(&input[node.span.byte_range()], token);
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(node.value, value);
            assert_eq!(report.tree.diagnostics[0].node_id, node.id);
            assert!(!format!("{:?}", report.tree.diagnostics).contains("PRIVATE"));
        }
        for token in ["200", "0200", "+200"] {
            let input = format!("RTSP/1.0 {token} OK\r\n\r\n");
            assert_eq!(
                RtspResponse::parse(&input).unwrap().status(),
                RtspStatus::OK
            );
            assert_eq!(
                RtspResponse::inspect_text(&input).parsed.unwrap().status(),
                RtspStatus::OK
            );
        }
    }

    #[test]
    fn session_and_sdp_are_wire_data_only() {
        let builder = RtspResponse::builder(RtspStatus::OK)
            .header(RtspHeader::Session, "PRIVATE_TOKEN;timeout=60")
            .unwrap()
            .body(
                crate::header::ContentType::Sdp,
                "v=0\r\ns=PRIVATE_SESSION\r\n",
            );
        assert!(!format!("{builder:?}").contains("PRIVATE_"));
        let response = builder.build().unwrap();
        let wire = response.to_string();
        assert!(wire.contains("PRIVATE_SESSION") && wire.contains("PRIVATE_TOKEN"));
        let debug = format!("{response:?} {response:#?} {:?}", response.headers());
        assert!(!debug.contains("PRIVATE_"));
    }

    #[test]
    fn options() {
        let response = RtspResponse::builder(crate::consts::status::RtspStatus::OK)
            .version(crate::consts::version::RtspVersion::V2)
            .header(RtspHeader::CSeq, "1")
            .unwrap()
            .header(
                RtspHeader::Public,
                "DESCRIBE, SETUP, TEARDOWN, PLAY, PAUSE, OPTIONS",
            )
            .unwrap()
            .header(
                RtspHeader::Supported,
                "play.basic, setup.rtp.rtcp.mux, play.scale",
            )
            .unwrap()
            .header(RtspHeader::Server, "PhonyServer/1.1")
            .unwrap()
            .build();
        assert!(response.is_ok());
        let text = "RTSP/2.0 200 OK\r\n\
CSeq: 1\r\n\
Public: DESCRIBE, SETUP, TEARDOWN, PLAY, PAUSE, OPTIONS\r\n\
Supported: play.basic, setup.rtp.rtcp.mux, play.scale\r\n\
Server: PhonyServer/1.1\r\n\r\n";
        assert_eq!(text.trim_end(), format!("{}", response.unwrap()).trim_end());
        let parsed = RtspResponse::parse(text);
        assert!(parsed.is_ok());
        assert_eq!(text.trim_end(), format!("{}", parsed.unwrap()).trim_end());
    }

    #[test]
    fn describe() {
        let body = "v=0\r\n\
o=MNobody 2890844526 2890842807 IN IP4 192.0.2.46\r\n\
s=SDP Seminar\r\n\
i=A Seminar on the session description protocol\r\n\
u=http://www.example.com/lectures/sdp.ps\r\n\
e=seminar@example.com (Seminar Management)\r\n\
c=IN IP4 0.0.0.0\r\n\
a=control:*\r\n\
t=2873397496 2873404696\r\n\
m=audio 3456 RTP/AVP 0\r\n\
a=control:audio\r\n\
m=video 2232 RTP/AVP 31\r\n\
a=control:video";

        let response = RtspResponse::builder(crate::consts::status::RtspStatus::OK)
            .version(crate::consts::version::RtspVersion::V2)
            .header(RtspHeader::CSeq, "312")
            .unwrap()
            .header(RtspHeader::Date, "Thu, 23 Jan 1997 15:35:06 GMT")
            .unwrap()
            .header(RtspHeader::Server, "PhonyServer/1.1")
            .unwrap()
            .header(
                RtspHeader::ContentBase,
                "rtsp://server.example.com/fizzle/foo/",
            )
            .unwrap()
            .body(crate::header::ContentType::Sdp, body.to_owned())
            .build();

        assert!(response.is_ok());
        let response = response.unwrap();

        let text = format!(
            "{}\r\n{}",
            "RTSP/2.0 200 OK\r\n\
CSeq: 312\r\n\
Date: Thu, 23 Jan 1997 15:35:06 GMT\r\n\
Server: PhonyServer/1.1\r\n\
Content-Base: rtsp://server.example.com/fizzle/foo/\r\n\
Content-Type: application/sdp\r\n\
Content-Length: 343\r\n",
            body
        );
        assert_eq!(text.trim_end(), format!("{}", response).trim_end());
        assert_eq!(response.body_text().unwrap().unwrap(), body);

        let parsed = RtspResponse::parse(&text);
        assert!(parsed.is_ok());
        let parsed = parsed.unwrap();
        assert_eq!(text.trim_end(), format!("{}", parsed).trim_end());
        assert!(parsed.body().is_some());
        assert_eq!(parsed.body_text().unwrap().unwrap().trim_end(), body);
        let debug = format!("{parsed:?} {parsed:#?} {:?}", parsed.headers());
        assert!(debug.contains("body_len"));
        for secret in ["MNobody", "Seminar", "fizzle", "PhonyServer"] {
            assert!(!debug.contains(secret));
        }
    }

    #[test]
    fn setup() {
        let response = RtspResponse::builder(RtspStatus::OK).version(RtspVersion::V2)
        .header(RtspHeader::CSeq, "302").unwrap()
        .header(RtspHeader::Date, "Thu, 23 Jan 1997 15:35:06 GMT").unwrap()
        .header(RtspHeader::Server, "PhonyServer/1.1").unwrap()
        .header(RtspHeader::Session, "QKyjN8nt2WqbWw4tIYof52;timeout=60").unwrap()
        .header(RtspHeader::Transport, "RTP/AVP;unicast;dest_addr=\"192.0.2.53:4588\"/\"192.0.2.53:4589\"; src_addr=\"198.51.100.241:6256\"/\"198.51.100.241:6257\"; ssrc=2A3F93ED").unwrap()
        .header(RtspHeader::AcceptRanges, "npt").unwrap()
        .header(RtspHeader::MediaProperties, "Random-Access=3.2, Time-Progressing, Time-Duration=3600.0").unwrap()
        .header(RtspHeader::MediaRange, "npt=0-2893.23").unwrap()
        .build();
        assert!(response.is_ok());
        let response = response.unwrap();
        let text = "RTSP/2.0 200 OK\r\n\
CSeq: 302\r\n\
Date: Thu, 23 Jan 1997 15:35:06 GMT\r\n\
Server: PhonyServer/1.1\r\n\
Session: QKyjN8nt2WqbWw4tIYof52;timeout=60\r\n\
Transport: RTP/AVP;unicast;dest_addr=\"192.0.2.53:4588\"/\"192.0.2.53:4589\"; src_addr=\"198.51.100.241:6256\"/\"198.51.100.241:6257\"; ssrc=2A3F93ED\r\n\
Accept-Ranges: npt\r\n\
Media-Properties: Random-Access=3.2, Time-Progressing, Time-Duration=3600.0\r\n\
Media-Range: npt=0-2893.23\r\n\r\n";
        assert_eq!(text.trim_end(), format!("{}", response).trim_end());
        let parsed = RtspResponse::parse(text);
        assert!(parsed.is_ok());
        assert_eq!(text.trim_end(), format!("{}", parsed.unwrap()).trim_end());
    }

    #[test]
    fn play() {
        let response = RtspResponse::builder(RtspStatus::OK)
            .version(RtspVersion::V2)
            .header(RtspHeader::CSeq, "836")
            .unwrap()
            .header(RtspHeader::Date, "Thu, 23 Jan 1997 15:35:06 GMT")
            .unwrap()
            .header(RtspHeader::Server, "PhonyServer/1.0")
            .unwrap()
            .header(RtspHeader::Range, "npt=3.51-324.39")
            .unwrap()
            .header(RtspHeader::SeekStyle, "First-Prior")
            .unwrap()
            .header(RtspHeader::Session, "ULExwZCXh2pd0xuFgkgZJW")
            .unwrap()
            .header(
                RtspHeader::RtpInfo,
                "url=\"rtsp://example.com/audio\" ssrc=0D12F123:seq=14783;rtptime=2345962545",
            )
            .unwrap()
            .build();
        assert!(response.is_ok());
        let response = response.unwrap();
        let text = "RTSP/2.0 200 OK\r\n\
CSeq: 836\r\n\
Date: Thu, 23 Jan 1997 15:35:06 GMT\r\n\
Server: PhonyServer/1.0\r\n\
Range: npt=3.51-324.39\r\n\
Seek-Style: First-Prior\r\n\
Session: ULExwZCXh2pd0xuFgkgZJW\r\n\
RTP-Info: url=\"rtsp://example.com/audio\" ssrc=0D12F123:seq=14783;rtptime=2345962545\r\n\r\n";
        assert_eq!(text.trim_end(), format!("{}", response).trim_end());
        let parsed = RtspResponse::parse(text);
        assert!(parsed.is_ok());
        assert_eq!(text.trim_end(), format!("{}", parsed.unwrap()).trim_end());
    }

    #[test]
    fn play_notify() {
        let response = RtspResponse::builder(RtspStatus::OK)
            .version(RtspVersion::V2)
            .header(RtspHeader::CSeq, "854")
            .unwrap()
            .header(RtspHeader::UserAgent, "PhonyClient/1.2")
            .unwrap()
            .header(RtspHeader::Session, "CDtUJfDQXJWtJ7Iqua2xOi")
            .unwrap()
            .build();
        assert!(response.is_ok());
        let text = "RTSP/2.0 200 OK\r\n\
CSeq: 854\r\n\
User-Agent: PhonyClient/1.2\r\n\
Session: CDtUJfDQXJWtJ7Iqua2xOi\r\n\r\n";
        let response = response.unwrap();
        assert_eq!(text.trim_end(), format!("{}", response).trim_end());
        let parsed = RtspResponse::parse(text);
        assert!(parsed.is_ok());
        assert_eq!(text.trim_end(), format!("{}", parsed.unwrap()).trim_end());
    }

    #[test]
    fn pause() {
        let response = RtspResponse::builder(RtspStatus::OK)
            .version(RtspVersion::V2)
            .header(RtspHeader::CSeq, "834")
            .unwrap()
            .header(RtspHeader::Date, "Thu, 23 Jan 1997 15:35:06 GMT")
            .unwrap()
            .header(RtspHeader::Session, "OoOUPyUwt0VeY9fFRHuZ6L")
            .unwrap()
            .header(RtspHeader::Range, "npt=45.76-75.00")
            .unwrap()
            .build();
        assert!(response.is_ok());
        let text = "RTSP/2.0 200 OK\r\n\
CSeq: 834\r\n\
Date: Thu, 23 Jan 1997 15:35:06 GMT\r\n\
Session: OoOUPyUwt0VeY9fFRHuZ6L\r\n\
Range: npt=45.76-75.00\r\n\r\n";
        let response = response.unwrap();
        assert_eq!(text.trim_end(), format!("{}", response).trim_end());
        let parsed = RtspResponse::parse(text);
        assert!(parsed.is_ok());
        assert_eq!(text.trim_end(), format!("{}", parsed.unwrap()).trim_end());
    }

    #[test]
    fn teardown() {
        let response = RtspResponse::builder(RtspStatus::OK)
            .version(RtspVersion::V2)
            .header(RtspHeader::CSeq, "892")
            .unwrap()
            .header(RtspHeader::Server, "PhonyServer/1.0")
            .unwrap()
            .build();
        assert!(response.is_ok());
        let text = "RTSP/2.0 200 OK\r\n\
CSeq: 892\r\n\
Server: PhonyServer/1.0\r\n\r\n";
        let response = response.unwrap();
        assert_eq!(text.trim_end(), format!("{}", response).trim_end());
        let parsed = RtspResponse::parse(text);
        assert!(parsed.is_ok());
        assert_eq!(text.trim_end(), format!("{}", parsed.unwrap()).trim_end());
    }

    #[test]
    fn get_parameter() {
        let response = RtspResponse::builder(RtspStatus::OK)
            .version(RtspVersion::V2)
            .header(RtspHeader::CSeq, "431")
            .unwrap()
            .header(RtspHeader::Session, "OccldOFFq23KwjYpAnBbUr")
            .unwrap()
            .header(RtspHeader::Server, "PhonyServer/1.1")
            .unwrap()
            .header(RtspHeader::Date, "Mon, 08 Mar 2010 13:43:23 GMT")
            .unwrap()
            .body(
                crate::header::ContentType::Parameters,
                "packets_received: 10\r\njitter: 0.3838".to_owned(),
            )
            .build();
        assert!(response.is_ok());
        let text = "RTSP/2.0 200 OK\r\n\
CSeq: 431\r\n\
Session: OccldOFFq23KwjYpAnBbUr\r\n\
Server: PhonyServer/1.1\r\n\
Date: Mon, 08 Mar 2010 13:43:23 GMT\r\n\
Content-Type: text/parameters\r\n\
Content-Length: 36\r\n";
        let body = "packets_received: 10\r\njitter: 0.3838";
        let text = format!("{}\r\n{}", text, body);
        let response = response.unwrap();
        assert_eq!(text.trim_end(), format!("{}", response).trim_end());
        assert!(response.body().is_some());
        assert_eq!(response.body_text().unwrap().unwrap(), body);

        let parsed = RtspResponse::parse(&text);
        assert!(parsed.is_ok());
        assert_eq!(text.trim_end(), format!("{}", parsed.unwrap()).trim_end());
    }

    #[test]
    fn get_parameter_incomplete() {
        let text = "RTSP/2.0 200 OK\r\n\
CSeq: 431\r\n\
Session: OccldOFFq23KwjYpAnBbUr\r\n\
Server: PhonyServer/1.1\r\n\
Date: Mon, 08 Mar 2010 13:43:23 GMT\r\n\
Content-Type: text/parameters\r\n\
Content-Length: 36\r\n";
        let body = "packets_received: 10\r\njitter: ";
        let text = format!("{}\r\n{}", text, body);
        let response = RtspResponse::try_parse_from_slice(text.as_bytes());
        assert!(response.is_ok());
        let response = response.unwrap();
        assert!(response.is_none());
    }

    #[test]
    fn set_parameter() {
        let response = RtspResponse::builder(RtspStatus::ParameterNotUnderstood)
            .version(RtspVersion::V2)
            .header(RtspHeader::CSeq, "421")
            .unwrap()
            .header(RtspHeader::Session, "iixT43KLc")
            .unwrap()
            .header(RtspHeader::Server, "PhonyServer/1.0")
            .unwrap()
            .header(RtspHeader::Date, "Mon, 08 Mar 2010 14:44:56 GMT")
            .unwrap()
            .body(
                crate::header::ContentType::Parameters,
                "barparam: barstuff".to_owned(),
            )
            .build();
        assert!(response.is_ok());
        let text = "RTSP/2.0 451 Parameter Not Understood\r\n\
CSeq: 421\r\n\
Session: iixT43KLc\r\n\
Server: PhonyServer/1.0\r\n\
Date: Mon, 08 Mar 2010 14:44:56 GMT\r\n\
Content-Type: text/parameters\r\n\
Content-Length: 18\r\n";
        let body = "barparam: barstuff";
        let text = format!("{}\r\n{}", text, body);
        let response = response.unwrap();
        assert_eq!(text.trim_end(), format!("{}", response).trim_end());
        assert!(response.body().is_some());
        assert_eq!(body, response.body_text().unwrap().unwrap());

        let parsed = RtspResponse::parse(&text);
        assert!(parsed.is_ok());
        let parsed = parsed.unwrap();
        assert_eq!(text.trim_end(), format!("{}", parsed).trim_end());
        assert!(parsed.body().is_some());
        assert_eq!(body, parsed.body_text().unwrap().unwrap());
    }

    #[test]
    fn redirect() {
        let response = RtspResponse::builder(RtspStatus::OK)
            .version(RtspVersion::V2)
            .header(RtspHeader::CSeq, "732")
            .unwrap()
            .header(RtspHeader::UserAgent, "PhonyClient/1.2")
            .unwrap()
            .header(RtspHeader::Session, "uZ3ci0K+Ld-M")
            .unwrap()
            .build();
        assert!(response.is_ok());
        let text = "RTSP/2.0 200 OK\r\n\
CSeq: 732\r\n\
User-Agent: PhonyClient/1.2\r\n\
Session: uZ3ci0K+Ld-M\r\n\r\n";
        let response = response.unwrap();
        assert_eq!(text.trim_end(), format!("{}", response).trim_end());
        assert!(response.body().is_none());
        let parsed = RtspResponse::parse(text);
        assert!(parsed.is_ok());
        let parsed = parsed.unwrap();
        assert_eq!(text.trim_end(), format!("{}", parsed).trim_end());
        assert!(parsed.body().is_none());
    }

    #[test]
    fn redirect_incomplete() {
        let text = "RTSP/2.0 200 OK\r\n\
CSeq: 732\r\n\
User-Agent: PhonyClient/1.2\r\n\
Session: uZ3ci0K+Ld-M";

        let response = RtspResponse::try_parse_from_slice(text.as_bytes());
        assert!(response.is_ok());
        let response = response.unwrap();
        assert!(response.is_none());
    }
}
