use std::str::FromStr;

use bytes::{Buf, Bytes};
use sdp_formats::{
    attributes::extension::{NoopSdpExtensionInspector, SdpExtensionInspector},
    session::Sdp,
};
use wire_codec::{
    ByteReader, ByteWriter, FieldSpec, StructSchema, TextCursor, TextInspect, TextInspectWith,
    WireDecode, WireEncode, WireFrame,
};

use crate::{
    consts::{common::SPACE_STR, methods::RtspMethod, version::RtspVersion},
    errors::RtspMessageError,
    header::{RtspHeader, RtspHeaders},
    util::try_read_line,
};

use super::{RtspRequest, RtspTarget};

fn original_target(raw: &str, uri: &RtspTarget) -> Result<Option<Box<str>>, RtspMessageError> {
    // A lossy decoding or ignored control character cannot be a Digest input.
    if raw.contains(char::is_control) || raw.contains(char::REPLACEMENT_CHARACTER) {
        return Err(RtspMessageError::InvalidRtspMessageFormat(
            "invalid request target",
        ));
    }
    Ok((raw != uri.as_str()).then(|| raw.into()))
}

impl RtspRequest {
    pub(crate) fn try_decode_after_first_line<B: Buf + Clone>(
        method: RtspMethod,
        rest_of_first_line: &str,
        reader: &mut ByteReader<B>,
    ) -> Result<Option<Self>, RtspMessageError> {
        let trimmed_parts: Vec<_> = rest_of_first_line.trim().split(SPACE_STR).collect();
        if trimmed_parts.len() != 2 {
            return Err(RtspMessageError::InvalidRtspMessageFormat(
                "invalid request line",
            ));
        }

        let uri = RtspTarget::parse(method, trimmed_parts[0])?;
        let version: RtspVersion = trimmed_parts[1].parse()?;
        let Some(headers) = RtspHeaders::try_decode(reader)? else {
            return Ok(None);
        };

        let length = headers.content_length()?;
        if reader.remaining() < length {
            return Ok(None);
        }
        let body = (length > 0)
            .then(|| reader.read_bytes(length))
            .transpose()?;
        Ok(Some(Self {
            method,
            original_target: original_target(trimmed_parts[0], &uri)?,
            uri,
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
            return Err(RtspMessageError::InvalidRtspMessageFormat(
                "invalid request line",
            ));
        };
        let Ok(method) = RtspMethod::from_str(first_word) else {
            return Err(RtspMessageError::InvalidRtspMessageFormat(
                "invalid request line",
            ));
        };

        let Some(req) = Self::try_decode_after_first_line(method, rest, &mut forked)? else {
            return Ok(None);
        };
        *reader = forked;
        Ok(Some(req))
    }

    pub fn try_parse_from_slice(buf: &[u8]) -> Result<Option<(Self, usize)>, RtspMessageError> {
        let mut reader = ByteReader::from_slice(buf);
        let initial = reader.remaining();
        let Some(req) = Self::try_decode(&mut reader)? else {
            return Ok(None);
        };
        Ok(Some((req, initial - reader.remaining())))
    }

    pub fn parse(s: &str) -> Result<Self, RtspMessageError> {
        Self::decode_exact(s.as_bytes())
    }
}

impl TextInspectWith<&dyn SdpExtensionInspector> for RtspRequest {
    type Error = RtspMessageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text_with<'a, C: TextCursor<'a>>(
        c: &mut C,
        ext: &dyn SdpExtensionInspector,
    ) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let first_line = c
            .next_line()
            .ok_or(RtspMessageError::InvalidRtspMessageFormat(
                "rtsp request is not complete",
            ))?;
        // The method precedes the version. Resolve it only after this entire
        // request line has been parsed successfully.
        const V1: &[(FieldSpec, FieldSpec)] = &[RtspRequest::F.method.binding_when(false)];
        const V2: &[(FieldSpec, FieldSpec)] = &[RtspRequest::F.method.binding()];
        let (method, uri, original_target, version) = c.select_fields(
            |c| {
                c.scope_str(f.request_line, first_line, |rc| {
                    let Some((method_tok, rest)) = rc.remaining_str().split_once(SPACE_STR) else {
                        return Err(RtspMessageError::InvalidRtspMessageFormat(
                            "invalid request line",
                        ));
                    };
                    let method = rc.parse_from_str::<RtspMethod, _, _>(
                        f.method.unresolved(),
                        method_tok,
                        |err| err,
                    )?;
                    let parts: Vec<&'a str> = rest.trim().split(SPACE_STR).collect();
                    if parts.len() != 2 {
                        return Err(RtspMessageError::InvalidRtspMessageFormat(
                            "invalid request line",
                        ));
                    }
                    let uri = rc.try_map_str(f.uri, parts[0], |u| RtspTarget::parse(method, u))?;
                    let version =
                        rc.parse_from_str::<RtspVersion, _, _>(f.version, parts[1], |e| e)?;
                    let original_target = original_target(parts[0], &uri)?;
                    Ok((method, uri, original_target, version))
                })
            },
            |(_, _, _, version)| match version {
                RtspVersion::V1 => V1,
                RtspVersion::V2 => V2,
                RtspVersion::Other(_) => &[],
            },
        )?;

        let mut entries = Vec::new();
        let mut hdr_idx = 0u32;
        loop {
            let Some((line, consumed)) = c.peek_line_crlf() else {
                return Err(RtspMessageError::InvalidRtspMessageFormat(
                    "the message headers are incomplete",
                ));
            };
            let _ = c.take_bytes(consumed)?;
            let trimmed = line.trim();
            if line.is_empty() {
                break;
            }
            let pair = c.scope_str_indexed(f.header, hdr_idx, trimmed, |ec| {
                let Some((raw_key, raw_value)) = ec.remaining_str().split_once(':') else {
                    return Err(RtspMessageError::InvalidRtspMessageFormat(
                        "invalid header line",
                    ));
                };
                let key = ec.parse_from_str::<RtspHeader, _, _>(f.header_name, raw_key, |e| e)?;
                let val_trimmed = raw_value.trim();
                key.inspect_value(ec, f.header_value, val_trimmed, &version);
                Ok::<_, RtspMessageError>((key, val_trimmed.to_owned()))
            })?;
            entries.push(pair);
            hdr_idx += 1;
        }
        let headers = RtspHeaders::new(entries);

        let length = headers.content_length()?;
        let body = if length > 0 {
            let raw_body = c.take_bytes(length).map_err(|err| match err {
                wire_codec::WireCodecError::InvalidData(msg) => {
                    RtspMessageError::InvalidRtspMessageFormat(msg)
                }
                _ => RtspMessageError::InvalidRtspMessageFormat("rtsp request is not complete"),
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
            Some(Bytes::copy_from_slice(raw_body.as_bytes()))
        } else {
            None
        };

        Ok(Self {
            method,
            original_target,
            uri,
            version,
            headers,
            body,
        })
    }
}

impl TextInspect for RtspRequest {
    type Error = RtspMessageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        Self::decode_text_with(cursor, &NoopSdpExtensionInspector)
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
        Self::try_decode(reader)?.ok_or(RtspMessageError::InvalidRtspMessageFormat(
            "rtsp request is not complete",
        ))
    }
}

impl WireEncode for RtspRequest {
    type Error = RtspMessageError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.write_head(writer)?;
        if let Some(body) = self.body() {
            writer.write_slice(body);
        }
        Ok(())
    }
}

impl WireFrame for RtspRequest {
    fn peek_frame_len(buf: &[u8]) -> Result<Option<usize>, Self::Error> {
        Ok(Self::try_parse_from_slice(buf)?.map(|(_, consumed)| consumed))
    }
}
