use std::{
    fmt,
    io::{self, BufRead, Read, Seek},
    str::FromStr,
};

use byteorder::ReadBytesExt;
use consts::{
    common::{LF, SPACE_STR},
    methods::RtspMethod,
    version::RtspVersion,
};
use errors::RtspMessageError;
use interleaved::{DOLLAR_SIGN, RtspInterleavedPacket};
use request::RtspRequest;
use response::RtspResponse;
use tokio_util::{
    bytes::{Buf, BufMut},
    codec::{Decoder, Encoder},
};
use utils::traits::{
    dynamic_sized_packet::DynamicSizedPacket,
    reader::{ReadFrom, TryReadFrom, TryReadRemainingFrom},
    writer::WriteTo,
};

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

impl<R: io::BufRead> ReadFrom<R> for RtspMessage {
    type Error = RtspMessageError;
    fn read_from(reader: &mut R) -> Result<Self, Self::Error> {
        let buffer = reader.fill_buf()?;
        let (res, position) = {
            let mut cursor = io::Cursor::new(buffer);
            (
                Self::try_read_from(&mut cursor)?.ok_or(
                    RtspMessageError::InvalidRtspMessageFormat(
                        "rtsp message is incomplete".to_string(),
                    ),
                ),
                cursor.position(),
            )
        };
        if res.is_ok() {
            reader.consume(position as usize);
        }
        res
    }
}

impl<R: AsRef<[u8]>> TryReadFrom<R> for RtspMessage {
    type Error = RtspMessageError;
    fn try_read_from(reader: &mut io::Cursor<R>) -> Result<Option<Self>, Self::Error> {
        if !reader.has_remaining() {
            return Ok(None);
        }

        let first_byte = reader.read_u8().unwrap();
        if first_byte == DOLLAR_SIGN {
            return RtspInterleavedPacket::try_read_remaining_from(first_byte, reader)
                .map(|interleaved| interleaved.map(Self::Interleaved));
        }
        reader.seek_relative(-1).unwrap();

        if !reader.fill_buf()?.contains(&LF) {
            return Ok(None);
        }
        let mut first_line = String::new();
        reader.fill_buf()?.read_line(&mut first_line)?;
        if let Some((first_word, _)) = first_line.split_once(SPACE_STR) {
            if let Ok(method) = RtspMethod::from_str(first_word) {
                reader.consume(first_word.len());
                return RtspRequest::try_read_remaining_from(method, reader)
                    .map(|req| req.map(Self::Request));
            }

            if let Ok(version) = RtspVersion::from_str(first_word) {
                reader.consume(first_word.len());
                return RtspResponse::try_read_remaining_from(version, reader)
                    .map(|res| res.map(Self::Response));
            }
        }

        Err(RtspMessageError::InvalidRtspMessageFormat(format!(
            "not a rtsp message: {}",
            first_line
        )))
    }
}

impl<W: io::Write> WriteTo<W> for RtspMessage {
    type Error = RtspMessageError;
    fn write_to(&self, writer: &mut W) -> Result<(), Self::Error> {
        match self {
            Self::Request(req) => write!(writer, "{}", req)?,
            Self::Response(res) => write!(writer, "{}", res)?,
            Self::Interleaved(interleaved) => interleaved.write_to(writer)?,
        }
        Ok(())
    }
}

impl fmt::Display for RtspMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Request(req) => write!(f, "{}", req),
            Self::Response(res) => write!(f, "{}", res),
            Self::Interleaved(interleaved) => {
                let mut bytes = Vec::with_capacity(interleaved.get_packet_bytes_count());
                interleaved.write_to(&mut bytes).unwrap();
                write!(f, "{}", String::from_utf8_lossy(bytes.as_ref()))
            }
        }
    }
}

#[derive(Debug)]
pub struct RtspMessageFramed;

impl Encoder<RtspMessage> for RtspMessageFramed {
    type Error = RtspMessageError;

    fn encode(
        &mut self,
        item: RtspMessage,
        dst: &mut tokio_util::bytes::BytesMut,
    ) -> Result<(), Self::Error> {
        item.write_to(&mut dst.writer())
    }
}

impl Decoder for RtspMessageFramed {
    type Error = RtspMessageError;
    type Item = RtspMessage;

    fn decode(
        &mut self,
        src: &mut tokio_util::bytes::BytesMut,
    ) -> Result<Option<Self::Item>, Self::Error> {
        let (res, position) = {
            let mut cursor = io::Cursor::new(&src);
            let res = RtspMessage::try_read_from(cursor.by_ref());
            (res, cursor.position())
        };
        if let Ok(Some(_)) = res {
            src.advance(position as usize);
        }
        res
    }
}

#[cfg(test)]
mod tests {
    use tokio_util::{bytes::BytesMut, codec::Decoder};

    use crate::{RtspMessage, RtspMessageFramed, consts::methods::RtspMethod, header::RtspHeader};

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
    fn decode_announce_split_headers_and_sdp_body() {
        assert_eq!(ANNOUNCE_BODY.len(), 120);

        let mut codec = RtspMessageFramed;
        let mut buf = BytesMut::new();

        // Segment 1: only headers arrive
        buf.extend_from_slice(ANNOUNCE_HEADERS.as_bytes());
        let first = codec.decode(&mut buf).unwrap();
        assert!(first.is_none());
        assert_eq!(buf.len(), ANNOUNCE_HEADERS.len());

        // Segment 2: SDP body arrives
        buf.extend_from_slice(ANNOUNCE_BODY.as_bytes());
        let second = codec.decode(&mut buf).unwrap();
        assert!(buf.is_empty());

        match second {
            Some(RtspMessage::Request(req)) => {
                assert_eq!(req.method(), RtspMethod::Announce);
                assert_eq!(req.headers().cseq(), Some(2));
                assert_eq!(req.body().map(String::as_str), Some(ANNOUNCE_BODY));
            }
            other => panic!("expected RtspMessage::Request, got {:?}", other),
        }
    }

    #[test]
    fn decode_announce_split_at_every_byte_boundary() {
        let full = format!("{}{}", ANNOUNCE_HEADERS, ANNOUNCE_BODY);

        for split in 1..full.len() {
            let mut codec = RtspMessageFramed;
            let mut buf = BytesMut::new();

            buf.extend_from_slice(&full.as_bytes()[..split]);
            let first = codec
                .decode(&mut buf)
                .unwrap_or_else(|e| panic!("failed at split {}: {:?}", split, e));
            assert!(first.is_none(), "expected None at split {}", split);
            assert_eq!(buf.len(), split, "buffer mutated early at split {}", split);

            buf.extend_from_slice(&full.as_bytes()[split..]);
            let second = codec
                .decode(&mut buf)
                .unwrap_or_else(|e| panic!("failed on second segment at split {}: {:?}", split, e));
            assert!(buf.is_empty(), "leftover bytes at split {}", split);

            match second {
                Some(RtspMessage::Request(req)) => {
                    assert_eq!(req.method(), RtspMethod::Announce);
                    assert_eq!(req.body().map(String::as_str), Some(ANNOUNCE_BODY));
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

        let mut codec = RtspMessageFramed;
        let mut buf = BytesMut::from(raw);
        let msg = codec.decode(&mut buf).unwrap();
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

        let mut codec = RtspMessageFramed;
        let mut buf = BytesMut::new();

        buf.extend_from_slice(headers.as_bytes());
        assert!(codec.decode(&mut buf).unwrap().is_none());
        assert_eq!(buf.len(), headers.len());

        buf.extend_from_slice(ANNOUNCE_BODY.as_bytes());
        let msg = codec.decode(&mut buf).unwrap();
        assert!(buf.is_empty());
        match msg {
            Some(RtspMessage::Response(res)) => {
                assert_eq!(res.body().as_deref(), Some(ANNOUNCE_BODY));
            }
            other => panic!("expected Response, got {:?}", other),
        }
    }

    #[test]
    fn decode_interleaved_split_across_segments() {
        let packet: [u8; 8] = [b'$', 0, 0, 4, 0x80, 0x60, 0x00, 0x01];
        let mut codec = RtspMessageFramed;
        let mut buf = BytesMut::new();

        buf.extend_from_slice(&packet[..5]);
        assert!(codec.decode(&mut buf).unwrap().is_none());
        assert_eq!(buf.len(), 5);

        buf.extend_from_slice(&packet[5..]);
        let msg = codec.decode(&mut buf).unwrap();
        assert!(buf.is_empty());
        match msg {
            Some(RtspMessage::Interleaved(pkt)) => {
                assert_eq!(pkt.channel_id, 0);
                assert_eq!(pkt.payload.as_ref(), &[0x80, 0x60, 0x00, 0x01]);
            }
            other => panic!("expected Interleaved, got {:?}", other),
        }
    }

    #[test]
    fn encode_and_decode_interleaved_preserves_binary_payload() {
        use tokio_util::{bytes::Bytes, codec::Encoder};

        let raw_rtp = vec![0x80, 0xe0, 0x12, 0x34, 0xff, 0xfe, 0x00, 0xab, 0xcd, 0xef];
        let mut codec = RtspMessageFramed;
        let mut buf = BytesMut::new();
        codec
            .encode(
                RtspMessage::Interleaved(crate::interleaved::RtspInterleavedPacket {
                    channel_id: 2,
                    payload: Bytes::from(raw_rtp.clone()),
                }),
                &mut buf,
            )
            .unwrap();

        assert_eq!(&buf[..4], &[b'$', 2, 0, raw_rtp.len() as u8]);
        assert_eq!(&buf[4..], raw_rtp.as_slice());

        let decoded = codec.decode(&mut buf).unwrap();
        assert!(buf.is_empty());
        match decoded {
            Some(RtspMessage::Interleaved(pkt)) => {
                assert_eq!(pkt.channel_id, 2);
                assert_eq!(pkt.payload.as_ref(), raw_rtp.as_slice());
            }
            other => panic!("expected Interleaved, got {:?}", other),
        }
    }
}
