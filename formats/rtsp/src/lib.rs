use std::{fmt, str::FromStr};

use bytes::{Buf, BytesMut};
use consts::{common::SPACE_STR, methods::RtspMethod, version::RtspVersion};
use errors::RtspMessageError;
use interleaved::{DOLLAR_SIGN, RtspInterleavedPacket};
use request::RtspRequest;
use response::RtspResponse;
#[cfg(feature = "framed")]
use tokio_util::codec::{Decoder, Encoder};
use util::try_read_line;
use wire_codec::{ByteReader, ByteWriter, FramedWireCodec, WireDecode, WireEncode, WireFrame};

pub mod consts;
pub mod errors;
pub mod header;
pub mod interleaved;
pub mod request;
pub mod response;
pub mod sdp_extension;
pub mod time;
mod util;

#[derive(Debug)]
pub enum RtspMessage {
    Request(RtspRequest),
    Response(RtspResponse),
    Interleaved(RtspInterleavedPacket),
}

impl RtspMessage {
    pub fn try_decode_text<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
    ) -> Result<Option<Self>, RtspMessageError> {
        let mut forked = reader.fork();
        let Some(first_line) = try_read_line(&mut forked)? else {
            return Ok(None);
        };
        if let Some((first_word, rest)) = first_line.split_once(SPACE_STR) {
            if let Ok(method) = RtspMethod::from_str(first_word) {
                let Some(req) =
                    RtspRequest::try_decode_after_first_line(method, rest, &mut forked)?
                else {
                    return Ok(None);
                };
                *reader = forked;
                return Ok(Some(Self::Request(req)));
            }

            if let Ok(version) = RtspVersion::from_str(first_word) {
                let Some(res) =
                    RtspResponse::try_decode_after_first_line(version, rest, &mut forked)?
                else {
                    return Ok(None);
                };
                *reader = forked;
                return Ok(Some(Self::Response(res)));
            }
        }

        Err(RtspMessageError::InvalidRtspMessageFormat(
            "invalid RTSP start line",
        ))
    }
}

impl WireDecode for RtspMessage {
    type Error = RtspMessageError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let first = reader.peek_u8()?;
        if first == DOLLAR_SIGN {
            return RtspInterleavedPacket::decode(reader).map(Self::Interleaved);
        }
        Self::try_decode_text(reader)?.ok_or(RtspMessageError::InvalidRtspMessageFormat(
            "rtsp message is incomplete",
        ))
    }
}

impl WireEncode for RtspMessage {
    type Error = RtspMessageError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        match self {
            Self::Request(req) => req.encode(writer),
            Self::Response(res) => res.encode(writer),
            Self::Interleaved(interleaved) => interleaved.encode(writer),
        }
    }

    fn encoded_size_hint(&self) -> usize {
        match self {
            Self::Interleaved(pkt) => pkt.encoded_len(),
            Self::Request(_) | Self::Response(_) => 256,
        }
    }
}

impl WireFrame for RtspMessage {
    fn peek_frame_len(buf: &[u8]) -> Result<Option<usize>, Self::Error> {
        if buf.is_empty() {
            return Ok(None);
        }
        if buf[0] == DOLLAR_SIGN {
            RtspInterleavedPacket::peek_frame_len(buf)
        } else {
            let mut reader = ByteReader::from_slice(buf);
            let initial = reader.remaining();
            Ok(Self::try_decode_text(&mut reader)?.map(|_| initial - reader.remaining()))
        }
    }
}

impl fmt::Display for RtspMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Request(req) => write!(f, "{}", req),
            Self::Response(res) => write!(f, "{}", res),
            Self::Interleaved(interleaved) => {
                let bytes = interleaved.encode_to_bytes().unwrap();
                write!(f, "{}", String::from_utf8_lossy(bytes.as_ref()))
            }
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct RtspMessageFramed {
    scanned: usize,
    line_start: usize,
    header_start: Option<usize>,
    header_count: usize,
    content_len: Option<usize>,
    frame_len: Option<usize>,
}

impl RtspMessageFramed {
    // Only scan new octets. Decode the URL and allocate header strings once,
    // after the complete entity has arrived.
    fn text_length(&mut self, src: &[u8]) -> Result<Option<usize>, RtspMessageError> {
        if let Some(len) = self.frame_len {
            return Ok(Some(len));
        }
        while self.scanned < src.len() {
            let pos = self.scanned;
            self.scanned += 1;
            if self.scanned - self.line_start > util::MAX_LINE_BYTES {
                return Err(RtspMessageError::LimitExceeded("line"));
            }
            if self
                .header_start
                .is_some_and(|start| self.scanned - start > util::MAX_HEADER_BYTES)
            {
                return Err(RtspMessageError::LimitExceeded("headers"));
            }
            if src[pos] != b'\n' {
                continue;
            }
            let raw = &src[self.line_start..pos];
            self.line_start = self.scanned;
            if self.header_start.is_none() {
                self.header_start = Some(self.scanned);
                continue;
            }
            let line = raw.strip_suffix(b"\r").unwrap_or(raw);
            if line.is_empty() {
                self.frame_len = Some(self.scanned + self.content_len.unwrap_or(0));
                break;
            }
            self.header_count += 1;
            if self.header_count > 128 {
                return Err(RtspMessageError::LimitExceeded("headers"));
            }
            let (key, value) = std::str::from_utf8(line)?
                .trim()
                .split_once(':')
                .ok_or(RtspMessageError::InvalidRtspMessageFormat("invalid header"))?;
            if key.eq_ignore_ascii_case(header::header_names::CONTENT_LENGTH) {
                if self.content_len.is_some() {
                    return Err(RtspMessageError::InvalidHeaderValue(
                        header::RtspHeader::ContentLength,
                    ));
                }
                self.content_len = Some(header::parse_content_length(value.trim())?);
            }
        }
        Ok(self.frame_len)
    }
}

impl RtspMessageFramed {
    /// Peek (channel ID, exclusive end offset) for complete interleaved frames,
    /// skipping complete control messages including their bodies. This is a
    /// framing hint only. Stop at the first incomplete or invalid boundary
    /// and leave all decoding and error reporting to the actual reader.
    pub fn interleaved_frame_ends(src: &[u8]) -> impl Iterator<Item = (u8, usize)> + '_ {
        let mut offset = 0;
        std::iter::from_fn(move || {
            loop {
                let input = &src[offset..];
                let (channel, len) = if *input.first()? == DOLLAR_SIGN {
                    let (channel, len) = RtspInterleavedPacket::peek_header(input).ok()??;
                    (Some(channel), len)
                } else {
                    (None, Self::default().text_length(input).ok()??)
                };
                if len > input.len() {
                    return None;
                }
                offset += len;
                if let Some(channel) = channel {
                    return Some((channel, offset));
                }
            }
        })
    }

    pub fn decode_frame(
        &mut self,
        src: &mut BytesMut,
    ) -> Result<Option<RtspMessage>, RtspMessageError> {
        if src.first() == Some(&DOLLAR_SIGN) {
            return FramedWireCodec::<RtspMessage>::new().decode_frame(src);
        }
        let Some(len) = self.text_length(src)? else {
            return Ok(None);
        };
        if src.len() < len {
            return Ok(None);
        }
        let message = RtspMessage::decode_exact(&src[..len])?;
        src.advance(len);
        *self = Self::default();
        Ok(Some(message))
    }
}

#[cfg(feature = "framed")]
impl Encoder<RtspMessage> for RtspMessageFramed {
    type Error = RtspMessageError;

    fn encode(&mut self, item: RtspMessage, dst: &mut BytesMut) -> Result<(), Self::Error> {
        FramedWireCodec::<RtspMessage>::new().encode(item, dst)
    }
}

#[cfg(feature = "framed")]
impl Decoder for RtspMessageFramed {
    type Error = RtspMessageError;
    type Item = RtspMessage;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        self.decode_frame(src)
    }
}

#[cfg(test)]
mod tests {
    use bytes::BytesMut;

    use crate::{
        RtspMessage, RtspMessageFramed,
        consts::{methods::RtspMethod, status::RtspStatus},
        errors::RtspMessageError,
        header::{ContentType, RtspHeader},
        interleaved::RtspInterleavedPacket,
        request::{RtspRequest, RtspTarget},
        response::RtspResponse,
    };
    use url::Url;
    use wire_codec::{WireDecode, WireEncode};

    #[test]
    fn invalid_numbers_retain_their_source_without_echoing_protocol_input() {
        use crate::{
            header::transport::TransportHeader,
            time::{absolute::AbsoluteTimeFormat, npt::Npt, smpte::Smpte},
        };
        use std::{
            error::Error,
            num::{ParseFloatError, ParseIntError},
        };

        let response = "RTSP/1.0 PRIVATE_STATUS bad\r\n\r\n";
        for error in [
            RtspResponse::parse(response).unwrap_err(),
            RtspMessage::decode_exact(response.as_bytes()).unwrap_err(),
            "RTP/AVP/TCP;interleaved=0-PRIVATE_CHANNEL"
                .parse::<TransportHeader>()
                .err()
                .unwrap(),
            "0:PRIVATE_MINUTES:0".parse::<Npt>().unwrap_err(),
            "0:0:PRIVATE_SECONDS".parse::<Smpte>().unwrap_err(),
        ] {
            assert!(
                matches!(error, RtspMessageError::InvalidInteger { .. }),
                "{error}"
            );
            assert!(error.source().unwrap().is::<ParseIntError>());
            let reason = yams_diagnostics::Diagnostic::diagnostic(&error).unwrap();
            assert_eq!(reason.code(), "rtsp.integer");
            assert!(!format!("{reason:?}").contains("PRIVATE_"));
            assert!(!format!("{error} {error:?}").contains("PRIVATE_"));
        }
        let error = "PRIVATE_DECIMAL".parse::<Npt>().unwrap_err();
        assert!(error.source().unwrap().is::<ParseFloatError>());
        assert!(!format!("{error} {error:?}").contains("PRIVATE_"));
        // Byte-indexed calendar components require ASCII at every boundary.
        assert!(matches!(
            "202\u{2603}12T010203Z".parse::<AbsoluteTimeFormat>(),
            Err(RtspMessageError::InvalidAbsoluteTime)
        ));
    }

    const ANNOUNCE_HEADERS: &str = "ANNOUNCE rtsp://127.0.0.1:8554/live/rtsp_test RTSP/1.0\r\n\
Content-Type: application/sdp\r\n\
CSeq: 2\r\n\
User-Agent: Lavf61.7.100\r\n\
Content-Length: 120\r\n\r\n";

    const ANNOUNCE_BODY: &str = "v=0\r\n\
o=- 0 0 IN IP4 127.0.0.1\r\n\
s=No Name\r\n\
c=IN IP4 127.0.0.1\r\n\
t=0 0\r\n\
a=tool:libavformat 61.7.100\r\n\
m=video 0 RTP/AVP 96\r\n";

    #[test]
    fn incremental_headers_handle_extensions_and_case_insensitive_lengths() {
        let mut codec = RtspMessageFramed::default();
        let mut buf = BytesMut::new();
        for b in
            b"RTSP/1.0 200 OK\r\ncseq: 8\r\nX-SessionCookie: token\r\ncontent-LENGTH: 2\r\n\r\na"
        {
            buf.extend_from_slice(&[*b]);
            assert!(codec.decode_frame(&mut buf).unwrap().is_none());
        }
        assert_eq!(codec.scanned, buf.len() - 1);
        buf.extend_from_slice(b"bRTSP/1.0 200 OK\r\n\r\n");
        let Some(RtspMessage::Response(response)) = codec.decode_frame(&mut buf).unwrap() else {
            panic!()
        };
        assert_eq!(response.headers().cseq(), Some(8));
        assert_eq!(response.body_text().unwrap(), Some("ab"));
        assert!(codec.decode_frame(&mut buf).unwrap().is_some());
        buf.extend_from_slice(b"RTSP/1.0 200 OK\r\n   \r\n\r\n");
        assert!(codec.decode_frame(&mut buf).is_err());
    }

    #[test]
    fn rejects_oversize_before_waiting_for_body_or_line_ending() {
        for bytes in [
            vec![b'A'; 8193],
            b"RTSP/1.0 200 OK\r\nContent-Length: 1048577\r\n\r\n".to_vec(),
            b"ANNOUNCE rtsp://host/live/a RTSP/1.0\r\nContent-Length: 1048577\r\n\r\n".to_vec(),
        ] {
            assert!(matches!(
                <super::RtspMessage as wire_codec::WireFrame>::peek_frame_len(&bytes),
                Err(super::RtspMessageError::LimitExceeded(_))
            ));
        }
    }

    #[test]
    fn decode_announce_split_headers_and_sdp_body() {
        assert_eq!(ANNOUNCE_BODY.len(), 120);

        let mut codec = RtspMessageFramed::default();
        let mut buf = BytesMut::new();

        // Segment 1: only headers arrive
        buf.extend_from_slice(ANNOUNCE_HEADERS.as_bytes());
        let first = codec.decode_frame(&mut buf).unwrap();
        assert!(first.is_none());
        assert_eq!(buf.len(), ANNOUNCE_HEADERS.len());

        // Segment 2: SDP body arrives
        buf.extend_from_slice(ANNOUNCE_BODY.as_bytes());
        let second = codec.decode_frame(&mut buf).unwrap();
        assert!(buf.is_empty());

        match second {
            Some(RtspMessage::Request(req)) => {
                assert_eq!(req.method(), RtspMethod::Announce);
                assert_eq!(req.headers().cseq(), Some(2));
                assert_eq!(req.body_text().unwrap(), Some(ANNOUNCE_BODY));
            }
            other => panic!("expected RtspMessage::Request, got {:?}", other),
        }
    }

    #[test]
    fn decode_announce_split_at_every_byte_boundary() {
        let full = format!("{}{}", ANNOUNCE_HEADERS, ANNOUNCE_BODY);

        for split in 1..full.len() {
            let mut codec = RtspMessageFramed::default();
            let mut buf = BytesMut::new();

            buf.extend_from_slice(&full.as_bytes()[..split]);
            let first = codec
                .decode_frame(&mut buf)
                .unwrap_or_else(|e| panic!("failed at split {}: {:?}", split, e));
            assert!(first.is_none(), "expected None at split {}", split);
            assert_eq!(buf.len(), split, "buffer mutated early at split {}", split);

            buf.extend_from_slice(&full.as_bytes()[split..]);
            let second = codec
                .decode_frame(&mut buf)
                .unwrap_or_else(|e| panic!("failed on second segment at split {}: {:?}", split, e));
            assert!(buf.is_empty(), "leftover bytes at split {}", split);

            match second {
                Some(RtspMessage::Request(req)) => {
                    assert_eq!(req.method(), RtspMethod::Announce);
                    assert_eq!(req.body_text().unwrap(), Some(ANNOUNCE_BODY));
                }
                other => panic!("expected Request at split {}, got {:?}", split, other),
            }
        }
    }

    #[test]
    fn decode_content_length_zero() {
        let raw = "OPTIONS rtsp://127.0.0.1:8554/live/rtsp_test RTSP/1.0\r\n\
CSeq: 1\r\n\
Content-Length: 0\r\n\r\n";

        let mut codec = RtspMessageFramed::default();
        let mut buf = BytesMut::from(raw);
        let msg = codec.decode_frame(&mut buf).unwrap();
        assert!(buf.is_empty());
        match msg {
            Some(RtspMessage::Request(req)) => {
                assert_eq!(req.method(), RtspMethod::Options);
                assert_eq!(
                    req.headers().get_unique(RtspHeader::ContentLength),
                    Some(&"0".to_string())
                );
                assert!(req.body().is_none());
            }
            other => panic!("expected Request, got {:?}", other),
        }
    }

    #[test]
    fn decode_response_split_headers_and_body() {
        let headers = "RTSP/1.0 200 OK\r\n\
CSeq: 3\r\n\
Content-Type: application/sdp\r\n\
Content-Length: 120\r\n\r\n";

        let mut codec = RtspMessageFramed::default();
        let mut buf = BytesMut::new();

        buf.extend_from_slice(headers.as_bytes());
        assert!(codec.decode_frame(&mut buf).unwrap().is_none());
        assert_eq!(buf.len(), headers.len());

        buf.extend_from_slice(ANNOUNCE_BODY.as_bytes());
        let msg = codec.decode_frame(&mut buf).unwrap();
        assert!(buf.is_empty());
        match msg {
            Some(RtspMessage::Response(res)) => {
                assert_eq!(res.body_text().unwrap(), Some(ANNOUNCE_BODY));
            }
            other => panic!("expected Response, got {:?}", other),
        }
    }

    #[test]
    fn interleaved_peek_skips_control_bodies_and_stops_at_incomplete_frames() {
        let control = b"RTSP/1.0 200 OK\r\nCSeq: 8\r\nContent-Length: 5\r\n\r\n$\x01\x00\x01x";
        let first = b"$\x02\x00\x01y";
        let second = b"$\x00\x00\x01z";
        let mut input = first.to_vec();
        input.extend_from_slice(control);
        input.extend_from_slice(control);
        input.extend_from_slice(second);
        for end in 0..input.len() {
            let mut frames = RtspMessageFramed::interleaved_frame_ends(&input[..end]);
            assert_eq!(
                frames.next(),
                (end >= first.len()).then_some((2, first.len()))
            );
            assert_eq!(frames.next(), None);
        }
        assert!(
            RtspMessageFramed::interleaved_frame_ends(&input)
                .eq([(2, first.len()), (0, input.len())])
        );
        let invalid = b"RTSP/1.0 200 OK\r\nBad header\r\n\r\n$\x00\x00\x01z";
        assert_eq!(
            RtspMessageFramed::interleaved_frame_ends(invalid).next(),
            None
        );
    }

    #[test]
    fn decode_interleaved_split_across_segments() {
        let packet: [u8; 8] = [b'$', 0, 0, 4, 0x80, 0x60, 0x00, 0x01];
        let mut codec = RtspMessageFramed::default();
        let mut buf = BytesMut::new();

        buf.extend_from_slice(&packet[..5]);
        assert!(codec.decode_frame(&mut buf).unwrap().is_none());
        assert_eq!(buf.len(), 5);

        buf.extend_from_slice(&packet[5..]);
        let msg = codec.decode_frame(&mut buf).unwrap();
        assert!(buf.is_empty());
        match msg {
            Some(RtspMessage::Interleaved(pkt)) => {
                assert_eq!(pkt.channel_id, 0);
                assert_eq!(pkt.payload().as_ref(), &[0x80, 0x60, 0x00, 0x01]);
            }
            other => panic!("expected Interleaved, got {:?}", other),
        }
    }

    #[test]
    fn encode_and_decode_interleaved_preserves_binary_payload() {
        use bytes::Bytes;

        let raw_rtp = vec![0x80, 0xe0, 0x12, 0x34, 0xff, 0xfe, 0x00, 0xab, 0xcd, 0xef];
        let mut codec = RtspMessageFramed::default();
        let mut buf = BytesMut::new();
        wire_codec::FramedWireCodec::new()
            .encode_frame(
                &RtspMessage::Interleaved(
                    crate::interleaved::RtspInterleavedPacket::try_new(
                        2,
                        Bytes::from(raw_rtp.clone()),
                    )
                    .unwrap(),
                ),
                &mut buf,
            )
            .unwrap();

        assert_eq!(&buf[..4], &[b'$', 2, 0, raw_rtp.len() as u8]);
        assert_eq!(&buf[4..], raw_rtp.as_slice());

        let decoded = codec.decode_frame(&mut buf).unwrap();
        assert!(buf.is_empty());
        match decoded {
            Some(RtspMessage::Interleaved(pkt)) => {
                assert_eq!(pkt.channel_id, 2);
                assert_eq!(pkt.payload().as_ref(), raw_rtp.as_slice());
            }
            other => panic!("expected Interleaved, got {:?}", other),
        }
    }

    #[test]
    fn request_target_checks_scheme_authority_and_method() {
        let server = RtspRequest::builder(RtspMethod::Options, RtspTarget::Asterisk)
            .build()
            .unwrap();
        let decoded = RtspRequest::parse(&server.to_string()).unwrap();
        assert_eq!(decoded.target(), &RtspTarget::Asterisk);
        assert!(decoded.uri().is_err());
        assert!(
            RtspRequest::builder(RtspMethod::Play, RtspTarget::Asterisk)
                .build()
                .is_err()
        );
        assert!(RtspRequest::parse("PLAY * RTSP/2.0\r\n\r\n").is_err());
        for uri in [
            "rtspx://example.org/live",
            "rtsp:live",
            "http://example.org",
            "rtsp://example.org/live#fragment",
        ] {
            let target = Url::parse(uri).unwrap();
            assert!(matches!(
                RtspRequest::builder(RtspMethod::Play, target).build(),
                Err(RtspMessageError::InvalidTarget)
            ));
        }
        for uri in ["rtsp://example.org/live", "rtsps://example.org/live"] {
            let target = Url::parse(uri).unwrap();
            let request = RtspRequest::builder(RtspMethod::Play, target.clone())
                .build()
                .unwrap();
            assert_eq!(request.uri().unwrap(), &target);
        }
    }

    #[test]
    fn entity_headers_are_reserved_for_body_finalization() {
        for header in [RtspHeader::ContentType, RtspHeader::ContentLength] {
            let request = || RtspRequest::builder(RtspMethod::Options, RtspTarget::Asterisk);
            let response = || RtspResponse::builder(RtspStatus::OK);
            assert!(matches!(
                request().header(header.clone(), "1"),
                Err(RtspMessageError::ReservedHeader(_))
            ));
            assert!(matches!(
                response().header(header.clone(), "1"),
                Err(RtspMessageError::ReservedHeader(_))
            ));
            let batch = [
                (RtspHeader::CSeq, "1".to_owned()),
                (header.clone(), "1".to_owned()),
            ];
            assert!(request().headers(batch.clone()).is_err());
            assert!(response().headers(batch).is_err());
            let mut reply = response().body(ContentType::Sdp, "abc").build().unwrap();
            assert!(reply.set_header(header, "1").is_err());
            assert!(
                reply
                    .set_header(RtspHeader::Server, "foo\r\nContent-Length: 99")
                    .is_err()
            );
            assert_eq!(reply.headers().content_length().unwrap(), 3);
        }
    }

    #[test]
    fn both_directions_preserve_exact_entity_octets() {
        let target = Url::parse("rtsp://example.org/live").unwrap();
        for bytes in [&b""[..], "\r\n视频".as_bytes(), &[0, 0xff, 0x80, b'\n']] {
            let request = RtspRequest::builder(RtspMethod::SetParameter, target.clone())
                .body(ContentType::Parameters, bytes)
                .build()
                .unwrap();
            let response = RtspResponse::builder(RtspStatus::OK)
                .body(ContentType::Parameters, bytes)
                .build()
                .unwrap();
            let request =
                RtspRequest::decode_exact(&request.encode_to_bytes().unwrap()[..]).unwrap();
            let response =
                RtspResponse::decode_exact(&response.encode_to_bytes().unwrap()[..]).unwrap();
            for (headers, body) in [
                (request.headers(), request.body()),
                (response.headers(), response.body()),
            ] {
                assert_eq!(headers.content_length().unwrap(), bytes.len());
                assert_eq!(headers.contains(RtspHeader::ContentType), !bytes.is_empty());
                assert_eq!(body, (!bytes.is_empty()).then_some(bytes));
            }
        }
    }

    #[test]
    fn interleaved_length_is_checked_at_construction() {
        let packet = RtspInterleavedPacket::try_new(9, vec![0xff; 65_535].into()).unwrap();
        let wire = packet.encode_to_bytes().unwrap();
        assert_eq!(&wire[..4], &[b'$', 9, 0xff, 0xff]);
        assert!(matches!(
            RtspInterleavedPacket::try_new(9, vec![0; 65_536].into()),
            Err(RtspMessageError::InvalidInterleavedDataLength(65_536))
        ));
    }

    #[test]
    fn header_lookup_keeps_literal_wire_spelling_and_unknown_extensions() {
        use wire_codec::TextInspect;

        let text = "RTSP/1.0 200 OK\r\ncseq: 8\r\nX-Example: token\r\n\r\n";
        let report = RtspResponse::inspect_text(text);
        assert_eq!(report.parsed.unwrap().headers().cseq(), Some(8));
        let version = report.tree.find_by_path("status_line.version").unwrap();
        assert_eq!(
            version.value_info().unwrap().key,
            wire_codec::ValueKey::Text("RTSP/1.0")
        );
        for (index, token) in [(0, "cseq"), (1, "X-Example")] {
            let node = report
                .tree
                .find_by_path(&format!("header[{index}].header_name"))
                .unwrap();
            assert_eq!(&text[node.span.byte_range()], token);
            assert!(node.value_info().is_none());
            assert!(
                node.desc
                    .semantics
                    .values
                    .unwrap()
                    .lookup_text("CSeq")
                    .is_some()
            );
        }
    }

    #[test]
    fn transport_inspection_uses_request_and_response_versions_without_changing_framing() {
        use crate::header::transport::TransportMode;
        use wire_codec::{BitHit, NodeStatus, TextInspect, ValueKey};

        for (version, expected) in [("1.0", None), ("2.0", Some("PLAY")), ("2.1", None)] {
            let headers = "tRaNsPoRt: RTP/AVP/TCP;unicast;mode=\"pLaY\"\r\n\r\n";
            let request = format!("SETUP rtsp://example.com/foo RTSP/{version}\r\n{headers}");
            let response = format!("RTSP/{version} 200 OK\r\n{headers}");
            let req = RtspRequest::inspect_text(&request);
            let resp = RtspResponse::inspect_text(&response);
            for message_headers in [
                req.parsed.unwrap().headers(),
                resp.parsed.unwrap().headers(),
                RtspRequest::parse(&request).unwrap().headers(),
                RtspResponse::parse(&response).unwrap().headers(),
            ] {
                assert!(matches!(
                    message_headers.transport().unwrap().mode.as_slice(),
                    [TransportMode::Play]
                ));
            }
            for (input, tree) in [(&request, req.tree), (&response, resp.tree)] {
                let mode = tree.find_by_path("header[0].header_value.mode").unwrap();
                assert_eq!(&input[mode.span.byte_range()], "pLaY");
                assert_eq!(tree.node_at_bit(mode.span.start), BitHit::Node(mode.id));
                assert_eq!(
                    mode.value_info().map(|row| row.key),
                    expected.map(ValueKey::Text)
                );
            }
        }

        let invalid_method = "pLaY rtsp://example.com/foo RTSP/1.0\r\n\r\n";
        assert!(RtspRequest::parse(invalid_method).is_err());
        let req = RtspRequest::inspect_text(invalid_method);
        assert!(req.parsed.is_err());
        let method = req.tree.find_by_path("request_line.method").unwrap();
        assert_eq!(method.status, NodeStatus::Invalid);
        assert!(method.value_info().is_none());

        // A bad Transport parameter is diagnosed by the optional subgrammar.
        let input = "RTSP/2.0 200 OK\r\nTransport: RTP/AVP/TCP;interleaved=bad\r\nCSeq: 8\r\n\r\n";
        let resp = RtspResponse::inspect_text(input);
        assert_eq!(resp.parsed.unwrap().headers().cseq(), Some(8));
        assert_eq!(
            RtspResponse::parse(input).unwrap().headers().cseq(),
            Some(8)
        );
        let bad = resp
            .tree
            .find_by_path("header[0].header_value.interleaved")
            .unwrap();
        assert_eq!(bad.status, NodeStatus::Invalid);
        assert_eq!(&input[bad.span.byte_range()], "bad");
        assert_eq!(resp.tree.diagnostics[0].node_id, bad.id);
    }

    #[test]
    fn mode_list_tokens_keep_their_own_wire_positions_in_requests_and_responses() {
        use crate::header::transport::TransportMode;
        use wire_codec::{BitHit, SyntaxValue, TextInspect};

        let headers = "Transport: RTP/AVP/TCP;mode=\"pLaY,foo, pLaY,RECORD\"\r\nCSeq: 5\r\n\r\n";
        for (version, play, record) in [
            ("1.0", None, Some("RECORD")),
            ("2.0", Some("PLAY"), None),
            ("2.1", None, None),
        ] {
            let request = format!("SETUP rtsp://example.com/foo RTSP/{version}\r\n{headers}");
            let response = format!("RTSP/{version} 200 OK\r\n{headers}");
            let req = RtspRequest::inspect_text(&request);
            let resp = RtspResponse::inspect_text(&response);
            for parsed in [
                req.parsed.unwrap().headers(),
                resp.parsed.unwrap().headers(),
                RtspRequest::parse(&request).unwrap().headers(),
                RtspResponse::parse(&response).unwrap().headers(),
            ] {
                assert_eq!(parsed.cseq(), Some(5));
                assert!(matches!(parsed.transport().unwrap().mode.as_slice(),
                    [TransportMode::Play, TransportMode::Other(ext), TransportMode::Play, TransportMode::Record] if ext == "foo"));
            }
            for (input, tree) in [(&request, req.tree), (&response, resp.tree)] {
                let start = input.find("pLaY").unwrap();
                for (i, offset, token, label) in [
                    (0, 0, "pLaY", play),
                    (1, 5, "foo", None),
                    (2, 10, "pLaY", play),
                    (3, 15, "RECORD", record),
                ] {
                    let node = tree
                        .find_by_path(&format!("header[0].header_value.mode[{i}]"))
                        .unwrap();
                    assert_eq!(
                        node.span.byte_range(),
                        start + offset..start + offset + token.len()
                    );
                    assert_eq!(&input[node.span.byte_range()], token);
                    assert_eq!(tree.node_at_bit(node.span.start), BitHit::Node(node.id));
                    assert_eq!(node.value, SyntaxValue::Text(token.into()));
                    assert_eq!(node.value_info().map(|row| row.label), label);
                    assert_eq!(node.meaning.as_deref(), label);
                }
            }
        }
    }

    #[test]
    fn invalid_mode_keeps_the_valid_prefix_and_following_message_headers() {
        use wire_codec::{NodeStatus, TextInspect};

        let headers = "Transport: RTP/AVP/TCP;mode=\"pLaY,bad/token\"\r\nCSeq: 7\r\n\r\n";
        let request = format!("SETUP rtsp://example.com/foo RTSP/2.0\r\n{headers}");
        let response = format!("RTSP/2.0 200 OK\r\n{headers}");
        let req = RtspRequest::inspect_text(&request);
        let resp = RtspResponse::inspect_text(&response);
        for parsed in [
            req.parsed.unwrap().headers(),
            resp.parsed.unwrap().headers(),
            RtspRequest::parse(&request).unwrap().headers(),
            RtspResponse::parse(&response).unwrap().headers(),
        ] {
            assert_eq!(parsed.cseq(), Some(7));
            assert!(parsed.transport().is_none());
        }
        for (input, tree) in [(&request, req.tree), (&response, resp.tree)] {
            let first = tree.find_by_path("header[0].header_value.mode[0]").unwrap();
            let bad = tree.find_by_path("header[0].header_value.mode[1]").unwrap();
            assert_eq!(first.meaning.as_deref(), Some("PLAY"));
            assert_eq!(&input[bad.span.byte_range()], "bad/token");
            assert_eq!(bad.status, NodeStatus::Invalid);
            assert_eq!(tree.diagnostics[0].node_id, bad.id);
            assert!(bad.value_info().is_none());
        }
    }

    #[test]
    fn method_lookup_waits_for_the_version_in_the_same_request_line() {
        use wire_codec::{InspectLabel, RefRole, TextInspect};
        for (method, v1, v2) in [
            ("PLAY", true, true),
            ("ANNOUNCE", true, false),
            ("RECORD", true, false),
            ("PLAY_NOTIFY", false, true),
        ] {
            let unbound = method.parse::<RtspMethod>().unwrap();
            assert!(unbound.inspect_label().is_none());
            assert!(unbound.value_info().is_none());
            for (version, assigned, source) in [
                ("1.0", v1, "RFC 2326 §10"),
                ("2.0", v2, "RFC 7826 Table 7"),
                ("1.1", false, ""),
            ] {
                let input = format!("{method} rtsp://example.com/foo RTSP/{version}\r\n\r\n");
                let report = RtspRequest::inspect_text(&input);
                assert_eq!(
                    report.parsed.unwrap().method(),
                    RtspRequest::parse(&input).unwrap().method()
                );
                let node = report.tree.find_by_path("request_line.method").unwrap();
                assert_eq!(&input[node.span.byte_range()], method);
                assert_eq!(
                    node.value_info().map(|v| v.label),
                    assigned.then_some(method)
                );
                assert_eq!(node.meaning.as_deref(), assigned.then_some(method));
                assert_eq!(
                    node.semantics()
                        .refs()
                        .filter(|r| r.role == RefRole::ValueTable)
                        .map(|r| r.citation())
                        .collect::<Vec<_>>(),
                    if source.is_empty() {
                        vec![]
                    } else {
                        vec![source]
                    },
                );
            }
        }
        let incomplete = "PLAY rtsp://example.com/foo\r\n";
        let report = RtspRequest::inspect_text(incomplete);
        assert!(report.parsed.is_err());
        assert!(RtspRequest::parse(incomplete).is_err());
        let method = report.tree.find_by_path("request_line.method").unwrap();
        assert!(method.desc.semantics.values.is_none());
        assert!(method.meaning.is_none());
    }

    #[test]
    fn rtsp_messages_and_interleaved_packets_expose_versioned_spec_citations() {
        use wire_codec::{NodeStatus, RefRole, TextInspect, WireInspect};

        let full_announce = format!("{ANNOUNCE_HEADERS}{ANNOUNCE_BODY}");
        let req_report = RtspRequest::inspect_text(&full_announce);
        assert!(req_report.parsed.is_ok());
        let method = req_report.tree.find_by_path("request_line.method").unwrap();
        assert_eq!(method.value_info().unwrap().label, "ANNOUNCE");
        let method_cites: Vec<_> = method.semantics().refs().map(|r| r.citation()).collect();
        assert_eq!(
            method_cites,
            [
                "RFC 2326 §10",
                "RFC 7826 §7.1",
                "RFC 2326 §6.1",
                "RFC 7826 §7",
                "RFC 2326 §6",
            ]
        );
        let hdr_name = req_report
            .tree
            .find_by_path("header[0].header_name")
            .unwrap();
        assert_eq!(hdr_name.value_info().unwrap().label, "Content-Type");
        assert_eq!(
            hdr_name
                .semantics()
                .refs()
                .filter(|r| r.role == RefRole::Syntax)
                .take(2)
                .map(|r| r.citation())
                .collect::<Vec<_>>(),
            ["RFC 7826 §5.2", "RFC 2326 §4.2"]
        );
        let body = req_report.tree.find_by_path("body").unwrap();
        assert_eq!(
            body.semantics()
                .refs()
                .take(2)
                .map(|r| r.citation())
                .collect::<Vec<_>>(),
            ["RFC 7826 §9", "RFC 2326 §4.3"]
        );

        let resp_text = "RTSP/2.0 200 OK\r\nCSeq: 3\r\nContent-Length: 2\r\n\r\nab";
        let resp_report = RtspResponse::inspect_text(resp_text);
        assert!(resp_report.parsed.is_ok());
        let status = resp_report.tree.find_by_path("status_line.status").unwrap();
        assert_eq!(
            status.value_info().unwrap().key,
            wire_codec::ValueKey::Exact(200)
        );
        let codes = status.desc.semantics.values.unwrap();
        assert_eq!(
            codes.lookup(452).unwrap().status,
            wire_codec::ValueStatus::Reserved
        );
        assert!(codes.lookup(499).is_none());
        assert_eq!(
            status
                .semantics()
                .refs()
                .filter(|r| r.role == RefRole::Syntax)
                .take(2)
                .map(|r| r.citation())
                .collect::<Vec<_>>(),
            ["RFC 7826 §8.1", "RFC 2326 §7.1.1"]
        );
        let reason = resp_report
            .tree
            .find_by_path("status_line.reason_phrase")
            .unwrap();
        assert_eq!(
            reason
                .semantics()
                .refs()
                .take(2)
                .map(|r| r.citation())
                .collect::<Vec<_>>(),
            ["RFC 7826 §8.1", "RFC 2326 §7.1.1"]
        );

        let packet: [u8; 8] = [b'$', 0, 0, 4, 0x80, 0x60, 0x00, 0x01];
        let pkt_report = RtspInterleavedPacket::inspect_slice(&packet);
        assert!(pkt_report.parsed.is_ok());
        let dollar = pkt_report.tree.find_by_path("dollar_sign").unwrap();
        let dollar_first = dollar.semantics().refs().next().unwrap();
        assert_eq!(dollar_first.role, RefRole::Constraint);
        assert_eq!(dollar_first.citation(), "RFC 7826 §14");
        let length = pkt_report.tree.find_by_path("length").unwrap();
        assert_eq!(length.desc.unit, Some("bytes"));
        assert_eq!(
            length.desc.semantics.quantity,
            Some(wire_codec::FieldQuantity::PayloadBytes)
        );
        let channel = pkt_report.tree.find_by_path("channel_id").unwrap();
        assert_eq!(
            channel.desc.semantics.domain,
            Some(wire_codec::ValueDomain::Negotiated)
        );
        assert_eq!(
            length
                .semantics()
                .refs()
                .map(|r| r.citation())
                .collect::<Vec<_>>(),
            ["RFC 7826 §14", "RFC 2326 §10.12"]
        );

        let bad_pkt = RtspInterleavedPacket::inspect_slice(&[b'!', 0, 0, 0]);
        assert!(bad_pkt.parsed.is_err());
        let bad_dollar = bad_pkt.tree.find_by_path("dollar_sign").unwrap();
        assert_eq!(bad_dollar.status, NodeStatus::Invalid);
        assert_eq!(
            bad_dollar.semantics().refs().next().unwrap().role,
            RefRole::Constraint
        );
    }
}
