use std::{fmt::Write as _, str::FromStr};

use sdp_formats::{
    attributes::extension::{NoopSdpExtensionInspector, SdpExtensionInspector},
    session::Sdp,
};
use tokio_util::bytes::Buf;
use wire_codec::{
    ByteReader, ByteWriter, StructSchema, TextCursor, TextInspect, TextInspectWith, WireDecode,
    WireEncode, WireFrame,
};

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

impl TextInspectWith<&dyn SdpExtensionInspector> for RtspResponse {
    type Error = RtspMessageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text_with<'a, C: TextCursor<'a>>(
        c: &mut C,
        ext: &dyn SdpExtensionInspector,
    ) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let first_line = c.next_line().ok_or_else(|| {
            RtspMessageError::InvalidRtspMessageFormat("rtsp response is not complete".into())
        })?;

        let (version, status) = c.scope_str(f.status_line, first_line, |sc| {
            let Some((ver_tok, rest)) = sc.remaining_str().split_once(SPACE_STR) else {
                return Err(RtspMessageError::InvalidRtspMessageFormat(format!(
                    "message is not a rtsp response, first line: {}",
                    first_line
                )));
            };
            let version = sc.parse_from_str::<RtspVersion, _, _>(f.version, ver_tok, |_| {
                RtspMessageError::InvalidRtspMessageFormat(format!(
                    "message is not a rtsp response, first line: {}",
                    first_line
                ))
            })?;
            let trimmed_rest = rest.trim();
            let Some((status_tok, reason_tok)) = trimmed_rest.split_once(SPACE_STR) else {
                return Err(RtspMessageError::InvalidRtspMessageFormat(rest.to_owned()));
            };
            let status = sc.try_map_uint_str(f.status, status_tok, |tok| {
                let code = tok.parse::<u16>().map_err(|_| {
                    RtspMessageError::InvalidRtspMessageFormat(format!(
                        "invalid status code: {}",
                        tok
                    ))
                })?;
                let st = RtspStatus::try_from(code)?;
                Ok::<_, RtspMessageError>((u64::from(code), st))
            })?;
            let _ = sc.record_str(f.reason_phrase, reason_tok.trim());
            Ok((version, status))
        })?;

        let mut entries = Vec::new();
        let mut hdr_idx = 0u32;
        loop {
            let Some((line, consumed)) = c.peek_line_crlf() else {
                return Err(RtspMessageError::InvalidRtspMessageFormat(
                    "the message headers are incomplete".into(),
                ));
            };
            let _ = c.take_bytes(consumed)?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                break;
            }
            let pair = c.scope_str_indexed(f.header, hdr_idx, trimmed, |ec| {
                let Some((raw_key, raw_value)) = ec.remaining_str().split_once(':') else {
                    return Err(RtspMessageError::InvalidRtspMessageFormat(format!(
                        "invalid header line: {}",
                        line
                    )));
                };
                let key = ec.parse_from_str::<RtspHeader, _, _>(f.header_name, raw_key, |e| e)?;
                let val_trimmed = raw_value.trim();
                let _ = ec.record_str(f.header_value, val_trimmed);
                Ok::<_, RtspMessageError>((key, val_trimmed.to_owned()))
            })?;
            entries.push(pair);
            hdr_idx += 1;
        }
        let headers = RtspHeaders::new(entries);

        let content_length = headers
            .get(RtspHeader::ContentLength)
            .first()
            .map(|s| s.parse::<usize>().ok());

        let body = if let Some(Some(length)) = content_length
            && length > 0
        {
            let raw_body = c.take_bytes(length).map_err(|err| match err {
                wire_codec::WireCodecError::InvalidData(msg) => {
                    RtspMessageError::InvalidRtspMessageFormat(msg.into())
                }
                _ => RtspMessageError::InvalidRtspMessageFormat(
                    "rtsp response is not complete".into(),
                ),
            })?;
            if C::TRACING {
                let is_sdp = headers
                    .get_unique(RtspHeader::ContentType)
                    .is_some_and(|ct| {
                        ct.len() >= 15
                            && ct
                                .as_bytes()
                                .windows(15)
                                .any(|w| w.eq_ignore_ascii_case(b"application/sdp"))
                    });
                if is_sdp {
                    let _ = c.scope_str(f.body, raw_body, |bc| Sdp::decode_text_with(bc, ext));
                } else {
                    let _ = c.record_str(f.body, raw_body);
                }
            }
            Some(raw_body.to_owned())
        } else {
            None
        };

        Ok(Self {
            status,
            version,
            headers,
            body,
        })
    }
}

impl TextInspect for RtspResponse {
    type Error = RtspMessageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        Self::decode_text_with(cursor, &NoopSdpExtensionInspector)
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
