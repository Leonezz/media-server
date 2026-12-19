#[cfg(test)]
mod tests {
    use url::Url;

    use crate::{
        consts::{methods::RtspMethod, version::RtspVersion},
        header::RtspHeader,
        request::RtspRequest,
    };

    #[test]
    fn digest_target_roundtrips_before_url_normalization_and_debug_is_redacted() {
        let target = "RTSP://server.example.com/live/./camera?layer=PRIVATE_LAYER";
        let text = format!(
            "DESCRIBE {target} RTSP/1.0\r\nCSeq: 1\r\nAuthorization: Bearer PRIVATE_AUTH\r\n\r\n"
        );
        let parsed = RtspRequest::parse(&text).unwrap();
        assert_eq!(parsed.request_target(), target);
        assert_ne!(parsed.request_target(), parsed.uri().unwrap().as_str());
        assert_eq!(parsed.to_string(), text);
        let debug = format!("{parsed:?} {:?} {:#?}", parsed.target(), parsed.headers());
        assert!(!debug.contains("PRIVATE_"));
        let builder = RtspRequest::builder(RtspMethod::Announce, parsed.target().clone())
            .body(crate::header::ContentType::Sdp, "s=PRIVATE_SESSION\r\n");
        assert!(!format!("{builder:#?}").contains("PRIVATE_"));
    }

    #[test]
    fn malformed_start_lines_and_headers_never_echo_the_request() {
        use wire_codec::{ByteReader, WireDecode};

        for text in [
            "DESCRIBE rtsp://host/live?token=PRIVATE_URI\r\n\r\n",
            "PRIVATE_METHOD rtsp://host/stream RTSP/1.0\r\n\r\n",
            "DESCRIBE rtsp://host/stream PRIVATE_VERSION\r\n\r\n",
            "DESCRIBE rtsp://host/live RTSP/1.0\r\nAuthorization PRIVATE_HEADER\r\n\r\n",
        ] {
            let mut reader = ByteReader::from_slice(text.as_bytes());
            let error = crate::RtspMessage::decode(&mut reader).unwrap_err();
            assert_eq!(reader.remaining(), text.len());
            for err in [error, RtspRequest::parse(text).unwrap_err()] {
                assert!(!format!("{err} {err:?}").contains("PRIVATE_"));
            }
        }
    }

    #[test]
    fn options() {
        let request = RtspRequest::builder(
            crate::consts::methods::RtspMethod::Options,
            "rtsp://server.example.com".parse::<Url>().unwrap(),
        )
        .version(RtspVersion::V2)
        .header(RtspHeader::CSeq, "1")
        .unwrap()
        .header(RtspHeader::UserAgent, "PhonyClient/1.2")
        .unwrap()
        .header(RtspHeader::ProxyRequire, "gzipped-messages")
        .unwrap()
        .header(RtspHeader::Supported, "play.basic")
        .unwrap()
        .build();
        assert!(request.is_ok());

        let text = "OPTIONS rtsp://server.example.com RTSP/2.0\r\n\
CSeq: 1\r\n\
User-Agent: PhonyClient/1.2\r\n\
Proxy-Require: gzipped-messages\r\n\
Supported: play.basic\r\n\r\n";

        assert_eq!(format!("{}", request.unwrap()).trim_end(), text.trim_end());
        let parsed = RtspRequest::parse(text);
        assert!(parsed.is_ok());
        assert_eq!(text.trim_end(), format!("{}", parsed.unwrap()).trim_end());
    }

    #[test]
    fn describe() {
        let request = RtspRequest::builder(
            crate::consts::methods::RtspMethod::Describe,
            "rtsp://server.example.com/fizzle/foo"
                .parse::<Url>()
                .unwrap(),
        )
        .version(RtspVersion::V2)
        .header(RtspHeader::CSeq, "312")
        .unwrap()
        .header(RtspHeader::UserAgent, "PhonyClient/1.2")
        .unwrap()
        .header(RtspHeader::Accept, "application/sdp, application/example")
        .unwrap()
        .build();
        assert!(request.is_ok());
        let text = "DESCRIBE rtsp://server.example.com/fizzle/foo RTSP/2.0\r\n\
CSeq: 312\r\n\
User-Agent: PhonyClient/1.2\r\n\
Accept: application/sdp, application/example\r\n\r\n";
        assert_eq!(text.trim_end(), format!("{}", request.unwrap()).trim_end());
        let parsed = RtspRequest::parse(text);
        assert!(parsed.is_ok());
        assert_eq!(text.trim_end(), format!("{}", parsed.unwrap()).trim_end());
    }

    #[test]
    fn setup() {
        let request = RtspRequest::builder(
            crate::consts::methods::RtspMethod::Setup,
            "rtsp://example.com/foo/bar/baz.rm".parse::<Url>().unwrap(),
        )
        .version(RtspVersion::V2)
        .header(RtspHeader::CSeq, "302")
        .unwrap()
        .header(
            RtspHeader::Transport,
            "RTP/AVP;unicast;dest_addr=\":4588\"/\":4589\", RTP/AVP/TCP;unicast;interleaved=0-1",
        )
        .unwrap()
        .header(RtspHeader::AcceptRanges, "npt, clock")
        .unwrap()
        .header(RtspHeader::UserAgent, "PhonyClient/1.2")
        .unwrap()
        .build();

        assert!(request.is_ok());
        let request = request.unwrap();

        let text = "SETUP rtsp://example.com/foo/bar/baz.rm RTSP/2.0\r\n\
CSeq: 302\r\n\
Transport: RTP/AVP;unicast;dest_addr=\":4588\"/\":4589\", RTP/AVP/TCP;unicast;interleaved=0-1\r\n\
Accept-Ranges: npt, clock\r\n\
User-Agent: PhonyClient/1.2\r\n\r\n";
        assert_eq!(text.trim_end(), format!("{}", request).trim_end());
        let parsed = RtspRequest::parse(text);
        assert!(parsed.is_ok());
        assert_eq!(text.trim_end(), format!("{}", parsed.unwrap()).trim_end());
    }

    #[test]
    fn play() {
        let request = RtspRequest::builder(
            RtspMethod::Play,
            "rtsp://example.com/audio".parse::<Url>().unwrap(),
        )
        .version(RtspVersion::V2)
        .header(RtspHeader::CSeq, "836")
        .unwrap()
        .header(RtspHeader::Session, "ULExwZCXh2pd0xuFgkgZJW")
        .unwrap()
        .header(RtspHeader::Range, "npt=3.52-")
        .unwrap()
        .header(RtspHeader::UserAgent, "PhonyClient/1.2")
        .unwrap()
        .build();
        assert!(request.is_ok());
        let request = request.unwrap();
        let text = "PLAY rtsp://example.com/audio RTSP/2.0\r\n\
CSeq: 836\r\n\
Session: ULExwZCXh2pd0xuFgkgZJW\r\n\
Range: npt=3.52-\r\n\
User-Agent: PhonyClient/1.2\r\n\r\n";
        assert_eq!(text.trim_end(), format!("{}", request).trim_end());
        let parsed = RtspRequest::parse(text);
        assert!(parsed.is_ok());
        assert_eq!(text.trim_end(), format!("{}", parsed.unwrap()).trim_end());
    }

    #[test]
    fn play_notify() {
        let request = RtspRequest::builder(RtspMethod::PlayNotify, "rtsp://example.com/fizzle/foo".parse::<Url>().unwrap())
            .version(RtspVersion::V2)
            .header(RtspHeader::CSeq, "854").unwrap()
            .header(RtspHeader::NotifyReason, "end-of-stream").unwrap()
            .header(RtspHeader::RequestStatus, "cseq=853 status=200 reason=\"OK\"").unwrap()
            .header(RtspHeader::Range, "npt=-145").unwrap()
            .header(RtspHeader::RtpInfo, "url=\"rtsp://example.com/fizzle/foo/audio\" ssrc=0D12F123:seq=14783;rtptime=2345962545, url=\"rtsp://example.com/fizzle/video\" ssrc=789DAF12:seq=57654;rtptime=2792482193").unwrap()
            .header(RtspHeader::Session, "CDtUJfDQXJWtJ7Iqua2xOi").unwrap()
            .header(RtspHeader::Date, "Mon, 08 Mar 2010 13:37:16 GMT").unwrap()
            .build();
        assert!(request.is_ok());
        let text = "PLAY_NOTIFY rtsp://example.com/fizzle/foo RTSP/2.0\r\n\
CSeq: 854\r\n\
Notify-Reason: end-of-stream\r\n\
Request-Status: cseq=853 status=200 reason=\"OK\"\r\n\
Range: npt=-145\r\n\
RTP-Info: url=\"rtsp://example.com/fizzle/foo/audio\" ssrc=0D12F123:seq=14783;rtptime=2345962545, url=\"rtsp://example.com/fizzle/video\" ssrc=789DAF12:seq=57654;rtptime=2792482193\r\n\
Session: CDtUJfDQXJWtJ7Iqua2xOi\r\n\
Date: Mon, 08 Mar 2010 13:37:16 GMT\r\n\r\n";
        let request = request.unwrap();
        assert_eq!(text.trim_end(), format!("{}", request).trim_end());
        let parsed = RtspRequest::parse(text);
        assert!(parsed.is_ok());
        assert_eq!(text.trim_end(), format!("{}", parsed.unwrap()).trim_end());
    }

    #[test]
    fn pause() {
        let request = RtspRequest::builder(
            RtspMethod::Pause,
            "rtsp://example.com/fizzle/foo".parse::<Url>().unwrap(),
        )
        .version(RtspVersion::V2)
        .header(RtspHeader::CSeq, "834")
        .unwrap()
        .header(RtspHeader::Session, "OoOUPyUwt0VeY9fFRHuZ6L")
        .unwrap()
        .header(RtspHeader::UserAgent, "PhonyClient/1.2")
        .unwrap()
        .build();
        assert!(request.is_ok());
        let text = "PAUSE rtsp://example.com/fizzle/foo RTSP/2.0\r\n\
CSeq: 834\r\n\
Session: OoOUPyUwt0VeY9fFRHuZ6L\r\n\
User-Agent: PhonyClient/1.2\r\n\r\n";
        let request = request.unwrap();
        assert_eq!(text.trim_end(), format!("{}", request).trim_end());
        let parsed = RtspRequest::parse(text);
        assert!(parsed.is_ok());
        assert_eq!(text.trim_end(), format!("{}", parsed.unwrap()).trim_end());
    }

    #[test]
    fn teardown() {
        let request = RtspRequest::builder(
            RtspMethod::TearDown,
            "rtsp://example.com/fizzle/foo".parse::<Url>().unwrap(),
        )
        .version(RtspVersion::V2)
        .header(RtspHeader::CSeq, "892")
        .unwrap()
        .header(RtspHeader::Session, "OccldOFFq23KwjYpAnBbUr")
        .unwrap()
        .header(RtspHeader::UserAgent, "PhonyClient/1.2")
        .unwrap()
        .build();
        assert!(request.is_ok());
        let request = request.unwrap();
        let text = "TEARDOWN rtsp://example.com/fizzle/foo RTSP/2.0\r\n\
CSeq: 892\r\n\
Session: OccldOFFq23KwjYpAnBbUr\r\n\
User-Agent: PhonyClient/1.2\r\n\r\n";
        assert_eq!(text.trim_end(), format!("{}", request).trim_end());
        let parsed = RtspRequest::parse(text);
        assert!(parsed.is_ok());
        assert_eq!(text.trim_end(), format!("{}", parsed.unwrap()).trim_end());
    }

    #[test]
    fn get_parameter() {
        let request = RtspRequest::builder(
            RtspMethod::GetParameter,
            "rtsp://example.com/fizzle/foo".parse::<Url>().unwrap(),
        )
        .version(RtspVersion::V2)
        .header(RtspHeader::CSeq, "431")
        .unwrap()
        .header(RtspHeader::UserAgent, "PhonyClient/1.2")
        .unwrap()
        .header(RtspHeader::Session, "OccldOFFq23KwjYpAnBbUr")
        .unwrap()
        .body(
            crate::header::ContentType::Parameters,
            "packets_received\r\njitter".to_owned(),
        )
        .build();
        assert!(request.is_ok());
        let request = request.unwrap();
        let text = "GET_PARAMETER rtsp://example.com/fizzle/foo RTSP/2.0\r\n\
CSeq: 431\r\n\
User-Agent: PhonyClient/1.2\r\n\
Session: OccldOFFq23KwjYpAnBbUr\r\n\
Content-Type: text/parameters\r\n\
Content-Length: 24\r\n";

        let body = "packets_received\r\njitter";
        let text = format!("{}\r\n{}", text, body);
        assert_eq!(text.trim_end(), format!("{}", request).trim_end());
        assert!(request.body().is_some());
        assert_eq!(request.body_text().unwrap().unwrap(), body);
        let parsed = RtspRequest::parse(&text);
        assert!(parsed.is_ok());
        let parsed = parsed.unwrap();
        assert_eq!(text, format!("{}", parsed));
        assert!(parsed.clone().body().is_some());
        assert_eq!(parsed.clone().body_text().unwrap().unwrap(), body);
    }

    #[test]
    fn get_parameter_incomplete() {
        let text = "GET_PARAMETER rtsp://example.com/fizzle/foo RTSP/2.0\r\n\
CSeq: 431\r\n\
User-Agent: PhonyClient/1.2\r\n\
Session: OccldOFFq23KwjYpAnBbUr\r\n\
Content-Type: text/parameters\r\n\
Content-Length: 24\r\n\r\n";
        let body = "packets_received\r\njitt";
        let text = format!("{text}{body}");

        let parsed = RtspRequest::try_parse_from_slice(text.as_bytes());
        assert!(parsed.is_ok());
        let parsed = parsed.unwrap();
        assert!(parsed.is_none());
    }

    #[test]
    fn set_parameter() {
        let request = RtspRequest::builder(
            RtspMethod::SetParameter,
            "rtsp://example.com/fizzle/foo".parse::<Url>().unwrap(),
        )
        .version(RtspVersion::V2)
        .header(RtspHeader::CSeq, "421")
        .unwrap()
        .header(RtspHeader::UserAgent, "PhonyClient/1.2")
        .unwrap()
        .header(RtspHeader::Session, "iixT43KLc")
        .unwrap()
        .header(RtspHeader::Date, "Mon, 08 Mar 2010 14:45:04 GMT")
        .unwrap()
        .body(
            crate::header::ContentType::Parameters,
            "barparam: barstuff".to_owned(),
        )
        .build();
        assert!(request.is_ok());
        let request = request.unwrap();
        let text = "SET_PARAMETER rtsp://example.com/fizzle/foo RTSP/2.0\r\n\
CSeq: 421\r\n\
User-Agent: PhonyClient/1.2\r\n\
Session: iixT43KLc\r\n\
Date: Mon, 08 Mar 2010 14:45:04 GMT\r\n\
Content-Type: text/parameters\r\n\
Content-Length: 18\r\n";
        let body = "barparam: barstuff";
        let text = format!("{}\r\n{}", text, body);
        assert_eq!(text.trim_end(), format!("{}", request).trim_end());
        assert!(request.body().is_some());
        assert_eq!(request.body_text().unwrap().unwrap(), body);

        let parsed = RtspRequest::parse(&text);
        assert!(parsed.is_ok());
        let parsed = parsed.unwrap();
        assert_eq!(text.trim_end(), format!("{}", parsed));
        assert_eq!(body, parsed.body_text().unwrap().unwrap());
    }

    #[test]
    fn redirect() {
        let request = RtspRequest::builder(
            RtspMethod::Redirect,
            "rtsp://example.com/fizzle/foo".parse::<Url>().unwrap(),
        )
        .version(RtspVersion::V2)
        .header(RtspHeader::CSeq, "732")
        .unwrap()
        .header(
            RtspHeader::Location,
            "rtsp://s2.example.com:8001/fizzle/foo",
        )
        .unwrap()
        .header(
            RtspHeader::TerminateReason,
            "Server-Admin ;time=19960213T143205Z",
        )
        .unwrap()
        .header(RtspHeader::Session, "uZ3ci0K+Ld-M")
        .unwrap()
        .header(RtspHeader::Date, "Thu, 13 Feb 1996 14:30:43 GMT")
        .unwrap()
        .build();
        assert!(request.is_ok());
        let text = "REDIRECT rtsp://example.com/fizzle/foo RTSP/2.0\r\n\
CSeq: 732\r\n\
Location: rtsp://s2.example.com:8001/fizzle/foo\r\n\
Terminate-Reason: Server-Admin ;time=19960213T143205Z\r\n\
Session: uZ3ci0K+Ld-M\r\n\
Date: Thu, 13 Feb 1996 14:30:43 GMT\r\n\r\n";
        let request = request.unwrap();
        assert_eq!(text.trim_end(), format!("{}", request).trim_end());
    }

    #[test]
    fn redirect_incomplete() {
        let text = "REDIRECT rtsp://example.com/fizzle/foo RTSP/2.0\r\n\
CSeq: 732\r\n\
Location: rtsp://s2.example.com:8001/fizzle/foo\r\n\
Terminate-Reason: Server-Admin ;time=19960213T143205Z\r\n\
Session: uZ3ci0K+Ld-M\r\n\
Date: Thu, 13 Feb 1996 14:30:43 GMT";

        let parsed = RtspRequest::try_parse_from_slice(text.as_bytes());
        assert!(parsed.is_ok());
        let parsed = parsed.unwrap();
        assert!(parsed.is_none());
    }
}
