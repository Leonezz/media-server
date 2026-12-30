#[cfg(test)]
mod tests {
    use crate::{
        consts::{status::RtspStatus, version::RtspVersion},
        header::RtspHeader,
        response::RtspResponse,
    };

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
