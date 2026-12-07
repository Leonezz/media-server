use std::{
    fmt::Write as _,
    io::{self, BufRead, Read},
    str::FromStr,
};

use tokio_util::bytes::Buf;
use url::Url;
use wire_codec::{ByteReader, ByteWriter, WireDecode, WireEncode, WireFrame};

use crate::{
    consts::{
        common::{CR_STR, LF, LF_STR, SPACE, SPACE_STR},
        methods::RtspMethod,
        version::RtspVersion,
    },
    errors::RtspMessageError,
    header::{RtspHeader, RtspHeaders},
    util::TextReader,
};

use super::RtspRequest;

impl RtspRequest {
    pub(crate) fn try_parse_remaining<R: AsRef<[u8]>>(
        header: RtspMethod,
        reader: &mut io::Cursor<R>,
    ) -> Result<Option<Self>, RtspMessageError> {
        if !reader.has_remaining() {
            return Ok(None);
        }
        if !TextReader::new(reader.by_ref()).expect(&[SPACE])? {
            return Err(RtspMessageError::InvalidRtspMessageFormat(
                "rtsp request first line expect a space".to_string(),
            ));
        }
        let Some(line) = TextReader::new(reader.by_ref()).try_read_line()? else {
            return Ok(None);
        };
        let trimed_line_parts: Vec<_> = line.trim().split(SPACE_STR).collect();
        if trimed_line_parts.len() != 2 {
            return Err(RtspMessageError::InvalidRtspMessageFormat(line));
        }

        let uri = trimed_line_parts[0].parse::<Url>()?;
        let version: RtspVersion = trimed_line_parts[1].parse()?;
        let Some(headers) = RtspHeaders::try_parse_cursor(reader.by_ref())? else {
            return Ok(None);
        };

        let content_length = headers
            .get(RtspHeader::ContentLength)
            .first()
            .map(|s| s.parse::<usize>().ok());

        let mut text_reader = TextReader::new(reader.by_ref());
        text_reader.skip_empty_lines()?;
        let body = if let Some(Some(length)) = content_length
            && length > 0
        {
            let Some(body_str) = text_reader.try_read_exact(length)? else {
                return Ok(None);
            };
            Some(
                body_str
                    .trim_start_matches(CR_STR)
                    .trim_start_matches(LF_STR)
                    .to_owned(),
            )
        } else {
            None
        };

        Ok(Some(Self {
            method: header,
            uri,
            version,
            headers,
            body,
        }))
    }

    pub fn try_parse_cursor<R: AsRef<[u8]>>(
        reader: &mut io::Cursor<R>,
    ) -> Result<Option<Self>, RtspMessageError> {
        if !reader.fill_buf()?.contains(&LF) {
            return Ok(None);
        }
        let mut first_line = String::new();
        reader.fill_buf()?.read_line(&mut first_line)?;

        if let Some((first_word, _)) = first_line.split_once(SPACE_STR)
            && let Ok(method) = RtspMethod::from_str(first_word)
        {
            reader.consume(first_word.len());
            return Self::try_parse_remaining(method, reader.by_ref());
        }
        Err(RtspMessageError::InvalidRtspMessageFormat(format!(
            "message is not rtsp request, first line: {}",
            first_line
        )))
    }

    pub fn try_parse_from_slice(buf: &[u8]) -> Result<Option<(Self, usize)>, RtspMessageError> {
        let mut cursor = io::Cursor::new(buf);
        let Some(req) = Self::try_parse_cursor(&mut cursor)? else {
            return Ok(None);
        };
        Ok(Some((req, cursor.position() as usize)))
    }

    pub fn parse(s: &str) -> Result<Self, RtspMessageError> {
        Self::decode_from_slice(s.as_bytes())
    }
}

impl FromStr for RtspRequest {
    type Err = RtspMessageError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl WireDecode for RtspRequest {
    type Error = RtspMessageError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let raw = reader.fork().read_remaining_vec();
        let Some((req, consumed)) = Self::try_parse_from_slice(&raw)? else {
            return Err(RtspMessageError::InvalidRtspMessageFormat(format!(
                "rtsp request is not complete: {}",
                String::from_utf8_lossy(&raw)
            )));
        };
        reader.advance(consumed)?;
        Ok(req)
    }
}

impl WireEncode for RtspRequest {
    type Error = RtspMessageError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        write!(writer.inner_mut(), "{self}")?;
        Ok(())
    }
}

impl WireFrame for RtspRequest {
    fn peek_frame_len(buf: &[u8]) -> Result<Option<usize>, Self::Error> {
        Ok(Self::try_parse_from_slice(buf)?.map(|(_, consumed)| consumed))
    }
}
