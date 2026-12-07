use std::{
    fmt::Write as _,
    io::{self, BufRead, Read},
    str::FromStr,
};

use tokio_util::bytes::Buf;
use wire_codec::{ByteReader, ByteWriter, WireDecode, WireEncode, WireFrame};

use crate::{
    consts::{
        common::{CR_STR, LF, LF_STR, SPACE, SPACE_STR},
        status::RtspStatus,
        version::RtspVersion,
    },
    errors::RtspMessageError,
    header::{RtspHeader, RtspHeaders},
    util::TextReader,
};

use super::RtspResponse;

impl RtspResponse {
    pub(crate) fn try_parse_remaining<R: AsRef<[u8]>>(
        header: RtspVersion,
        reader: &mut io::Cursor<R>,
    ) -> Result<Option<Self>, RtspMessageError> {
        if !reader.has_remaining() {
            return Ok(None);
        }

        if !TextReader::new(reader.by_ref()).expect(&[SPACE])? {
            return Err(RtspMessageError::InvalidRtspMessageFormat(
                "rtsp response first line expect a space".to_string(),
            ));
        }

        let Some(line) = TextReader::new(reader.by_ref()).try_read_line()? else {
            return Ok(None);
        };
        let trimed_line_parts: Vec<_> = line.trim().split(SPACE_STR).collect();
        if trimed_line_parts.len() < 2 {
            return Err(RtspMessageError::InvalidRtspMessageFormat(line));
        }

        let status: RtspStatus = trimed_line_parts[0]
            .parse::<u16>()
            .map_err(|_| {
                RtspMessageError::InvalidRtspMessageFormat(format!(
                    "invalid status code: {}",
                    trimed_line_parts[0]
                ))
            })?
            .try_into()?;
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
            status,
            version: header,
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
            && let Ok(version) = RtspVersion::from_str(first_word)
        {
            reader.consume(first_word.len());
            return Self::try_parse_remaining(version, reader);
        }
        Err(RtspMessageError::InvalidRtspMessageFormat(format!(
            "message is not a rtsp response, first line: {}",
            first_line
        )))
    }

    pub fn try_parse_from_slice(buf: &[u8]) -> Result<Option<(Self, usize)>, RtspMessageError> {
        let mut cursor = io::Cursor::new(buf);
        let Some(res) = Self::try_parse_cursor(&mut cursor)? else {
            return Ok(None);
        };
        Ok(Some((res, cursor.position() as usize)))
    }

    pub fn parse(s: &str) -> Result<Self, RtspMessageError> {
        Self::decode_from_slice(s.as_bytes())
    }
}

impl FromStr for RtspResponse {
    type Err = RtspMessageError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl WireDecode for RtspResponse {
    type Error = RtspMessageError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let raw = reader.fork().read_remaining_vec();
        let Some((res, consumed)) = Self::try_parse_from_slice(&raw)? else {
            return Err(RtspMessageError::InvalidRtspMessageFormat(format!(
                "rtsp response is not complete: {}",
                String::from_utf8_lossy(&raw)
            )));
        };
        reader.advance(consumed)?;
        Ok(res)
    }
}

impl WireEncode for RtspResponse {
    type Error = RtspMessageError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        write!(writer.inner_mut(), "{self}")?;
        Ok(())
    }
}

impl WireFrame for RtspResponse {
    fn peek_frame_len(buf: &[u8]) -> Result<Option<usize>, Self::Error> {
        Ok(Self::try_parse_from_slice(buf)?.map(|(_, consumed)| consumed))
    }
}
