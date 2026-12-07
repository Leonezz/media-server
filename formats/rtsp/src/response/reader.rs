use std::{fmt::Write as _, str::FromStr};

use tokio_util::bytes::Buf;
use wire_codec::{ByteReader, ByteWriter, WireDecode, WireEncode, WireFrame};

use crate::{
    consts::{
        common::{CR_STR, LF_STR, SPACE_STR},
        status::RtspStatus,
        version::RtspVersion,
    },
    errors::RtspMessageError,
    header::{RtspHeader, RtspHeaders},
    util::{skip_empty_lines, try_read_line},
};

use super::RtspResponse;

impl RtspResponse {
    pub(crate) fn try_decode_after_first_line<B: Buf + Clone>(
        version: RtspVersion,
        rest_of_first_line: &str,
        reader: &mut ByteReader<B>,
    ) -> Result<Option<Self>, RtspMessageError> {
        let trimmed_parts: Vec<_> = rest_of_first_line.trim().split(SPACE_STR).collect();
        if trimmed_parts.len() < 2 {
            return Err(RtspMessageError::InvalidRtspMessageFormat(
                rest_of_first_line.to_owned(),
            ));
        }

        let status: RtspStatus = trimmed_parts[0]
            .parse::<u16>()
            .map_err(|_| {
                RtspMessageError::InvalidRtspMessageFormat(format!(
                    "invalid status code: {}",
                    trimmed_parts[0]
                ))
            })?
            .try_into()?;
        let Some(headers) = RtspHeaders::try_decode(reader)? else {
            return Ok(None);
        };
        let content_length = headers
            .get(RtspHeader::ContentLength)
            .first()
            .map(|s| s.parse::<usize>().ok());

        skip_empty_lines(reader)?;
        let body = if let Some(Some(length)) = content_length
            && length > 0
        {
            if reader.remaining() < length {
                return Ok(None);
            }
            let body_bytes = reader.read_bytes(length)?;
            let body_str = String::from_utf8_lossy(&body_bytes);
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
            version,
            headers,
            body,
        }))
    }

    pub fn try_decode<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
    ) -> Result<Option<Self>, RtspMessageError> {
        let mut forked = reader.fork();
        let Some(first_line) = try_read_line(&mut forked)? else {
            return Ok(None);
        };

        let Some((first_word, rest)) = first_line.split_once(SPACE_STR) else {
            return Err(RtspMessageError::InvalidRtspMessageFormat(format!(
                "message is not a rtsp response, first line: {}",
                first_line
            )));
        };
        let Ok(version) = RtspVersion::from_str(first_word) else {
            return Err(RtspMessageError::InvalidRtspMessageFormat(format!(
                "message is not a rtsp response, first line: {}",
                first_line
            )));
        };

        let Some(res) = Self::try_decode_after_first_line(version, rest, &mut forked)? else {
            return Ok(None);
        };
        *reader = forked;
        Ok(Some(res))
    }

    pub fn try_parse_from_slice(buf: &[u8]) -> Result<Option<(Self, usize)>, RtspMessageError> {
        let mut reader = ByteReader::from_slice(buf);
        let initial = reader.remaining();
        let Some(res) = Self::try_decode(&mut reader)? else {
            return Ok(None);
        };
        Ok(Some((res, initial - reader.remaining())))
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
        Self::try_decode(reader)?.ok_or_else(|| {
            RtspMessageError::InvalidRtspMessageFormat("rtsp response is not complete".into())
        })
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
