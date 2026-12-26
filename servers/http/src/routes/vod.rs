//! Local VOD file serving with admission control, symlink containment, and RFC 9110 Range support.

use std::io::SeekFrom;

use axum::{
    Extension,
    body::Body,
    extract::{FromRequestParts, State},
    http::{Method, StatusCode, header, request::Parts},
    response::{IntoResponse, Response},
};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::bytes::Bytes;

use server_utils::{
    auth::{AuthProtocol, AuthorizedRequest, PlayIntent},
    params::{ParamError, decode_segment, parse_playback},
};
use stream_types::StreamIdentifier;

use crate::{
    errors::{HttpServerError, HttpServerResult},
    server::HttpServerContext,
    sessions::{PlaybackLifetime, vod::is_safe_vod_name},
};

use super::media::{admit, single_header};

const VOD_CHUNK_BYTES: usize = 64 * 1024;

pub(crate) struct VodRequest {
    request: AuthorizedRequest<PlayIntent>,
    file: String,
    range_header: Option<String>,
    is_head: bool,
}

fn parse_vod_path(path: &str) -> Result<(StreamIdentifier, String), ParamError> {
    let tail = path.strip_prefix("/vod/v1/").ok_or(ParamError::Target)?;
    let parts: Vec<&str> = tail.split('/').collect();
    let [raw_app, raw_stream, raw_file] = parts.as_slice() else {
        return Err(ParamError::Target);
    };
    let app = decode_segment(raw_app)?;
    let stream_name = decode_segment(raw_stream)?;
    let file = decode_segment(raw_file)?;
    if !is_safe_vod_name(&app) || !is_safe_vod_name(&stream_name) || !is_safe_vod_name(&file) {
        return Err(ParamError::Target);
    }
    let stream = StreamIdentifier::new(app, stream_name).map_err(|_| ParamError::Target)?;
    Ok((stream, file))
}

impl FromRequestParts<HttpServerContext> for VodRequest {
    type Rejection = HttpServerError;

    async fn from_request_parts(
        parts: &mut Parts,
        ctx: &HttpServerContext,
    ) -> HttpServerResult<Self> {
        let (stream, file) = parse_vod_path(parts.uri.path())?;
        let options = parse_playback(parts.uri.query())?;
        let protocol = if file.ends_with(".m3u8") {
            AuthProtocol::Hls
        } else if file.ends_with(".mpd") {
            AuthProtocol::Dash
        } else {
            AuthProtocol::HttpFmp4
        };
        let request = admit(parts, ctx, protocol, PlayIntent { stream, options }).await?;
        let range_header = single_header(&parts.headers, header::RANGE)?.map(str::to_owned);
        Ok(Self {
            request,
            file,
            range_header,
            is_head: parts.method == Method::HEAD,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParsedRange {
    Full,
    Partial { start: u64, end: u64 },
    Unsatisfiable,
}

fn parse_single_byte_range(header_val: Option<&str>, total_len: u64) -> ParsedRange {
    let Some(raw) = header_val else {
        return ParsedRange::Full;
    };
    let trimmed = raw.trim();
    // RFC 9110 §14.2: ignore unknown range units (case-insensitive `bytes=`).
    let Some((unit, spec)) = trimmed.split_once('=') else {
        return ParsedRange::Full;
    };
    if !unit.trim().eq_ignore_ascii_case("bytes") {
        return ParsedRange::Full;
    }
    // RFC 9110 §14.1.2: servers that do not emit multipart/byteranges may ignore multi-range requests.
    if spec.contains(',') {
        return ParsedRange::Full;
    }
    if total_len == 0 {
        return ParsedRange::Unsatisfiable;
    }
    let Some((s_str, e_str)) = spec.split_once('-') else {
        return ParsedRange::Full;
    };
    let s_str = s_str.trim();
    let e_str = e_str.trim();
    match (s_str.is_empty(), e_str.is_empty()) {
        (true, true) => ParsedRange::Full,
        (true, false) => {
            let Ok(suffix) = e_str.parse::<u64>() else {
                return ParsedRange::Full;
            };
            if suffix == 0 {
                return ParsedRange::Unsatisfiable;
            }
            let len = suffix.min(total_len);
            ParsedRange::Partial {
                start: total_len - len,
                end: total_len - 1,
            }
        }
        (false, true) => {
            let Ok(start) = s_str.parse::<u64>() else {
                return ParsedRange::Full;
            };
            if start >= total_len {
                return ParsedRange::Unsatisfiable;
            }
            ParsedRange::Partial {
                start,
                end: total_len - 1,
            }
        }
        (false, false) => {
            let (Ok(start), Ok(end)) = (s_str.parse::<u64>(), e_str.parse::<u64>()) else {
                return ParsedRange::Full;
            };
            if start > end {
                return ParsedRange::Full;
            }
            if start >= total_len {
                return ParsedRange::Unsatisfiable;
            }
            ParsedRange::Partial {
                start,
                end: end.min(total_len - 1),
            }
        }
    }
}

fn vod_content_type(file: &str) -> &'static str {
    if file.ends_with(".m3u8") {
        "application/vnd.apple.mpegurl"
    } else if file.ends_with(".mpd") {
        "application/dash+xml"
    } else if file.ends_with(".vtt") {
        "text/vtt; charset=utf-8"
    } else if file.ends_with(".cmfv") || file.ends_with(".mp4") || file.ends_with(".m4s") {
        "video/mp4"
    } else {
        "application/octet-stream"
    }
}

pub(crate) async fn serve(
    State(ctx): State<HttpServerContext>,
    vod_req: VodRequest,
) -> HttpServerResult<Response> {
    let Some(manager) = ctx.vod_archive.as_ref() else {
        return Err(StatusCode::NOT_FOUND.into());
    };
    let intent = vod_req.request.payload();
    let candidate = manager
        .canonical_root()
        .join(intent.stream.app())
        .join(intent.stream.stream_name())
        .join(&vod_req.file);

    let canonical = match tokio::fs::canonicalize(&candidate).await {
        Ok(p) => p,
        Err(_) => return Err(StatusCode::NOT_FOUND.into()),
    };
    if !canonical.starts_with(manager.canonical_root()) {
        return Err(StatusCode::NOT_FOUND.into());
    }

    let mut file = match tokio::fs::File::open(&canonical).await {
        Ok(f) => f,
        Err(_) => return Err(StatusCode::NOT_FOUND.into()),
    };
    let meta = match file.metadata().await {
        Ok(m) if m.is_file() => m,
        _ => return Err(StatusCode::NOT_FOUND.into()),
    };
    let total_len = meta.len();
    let content_type = vod_content_type(&vod_req.file);

    let (status, start, len, content_range) =
        match parse_single_byte_range(vod_req.range_header.as_deref(), total_len) {
            ParsedRange::Full => (StatusCode::OK, 0, total_len, None),
            ParsedRange::Partial { start, end } => (
                StatusCode::PARTIAL_CONTENT,
                start,
                end - start + 1,
                Some(format!("bytes {start}-{end}/{total_len}")),
            ),
            ParsedRange::Unsatisfiable => {
                return Ok((
                    StatusCode::RANGE_NOT_SATISFIABLE,
                    [
                        (header::ACCEPT_RANGES, "bytes".to_owned()),
                        (header::CONTENT_RANGE, format!("bytes */{total_len}")),
                    ],
                    Body::empty(),
                )
                    .into_response());
            }
        };

    let mut headers = vec![
        (header::CONTENT_TYPE, content_type.to_owned()),
        (header::ACCEPT_RANGES, "bytes".to_owned()),
        (header::CONTENT_LENGTH, len.to_string()),
        (header::CACHE_CONTROL, "private, no-store".to_owned()),
    ];
    if let Some(cr) = content_range {
        headers.push((header::CONTENT_RANGE, cr));
    }

    let mut resp_headers = axum::http::HeaderMap::new();
    for (k, v) in headers {
        if let Ok(hv) = axum::http::HeaderValue::from_str(&v) {
            resp_headers.insert(k, hv);
        }
    }

    if vod_req.is_head {
        return Ok((status, resp_headers, Body::empty()).into_response());
    }

    if start > 0 {
        file.seek(SeekFrom::Start(start))
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    }
    let expires_at = vod_req.request.grant().expires_at;
    let limited = file.take(len);
    let stream =
        futures::stream::try_unfold((limited, expires_at), |(mut reader, deadline)| async move {
            let mut buf = vec![0u8; VOD_CHUNK_BYTES];
            let read_res = if let Some(at) = deadline {
                tokio::select! {
                    biased;
                    _ = tokio::time::sleep_until(at) => {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "VOD playback authorization expired mid-transfer",
                        ));
                    }
                    res = reader.read(&mut buf) => res,
                }
            } else {
                reader.read(&mut buf).await
            };
            let n = read_res?;
            if n == 0 {
                return Ok::<_, std::io::Error>(None);
            }
            buf.truncate(n);
            Ok(Some((Bytes::from(buf), (reader, deadline))))
        });
    let lifetime = PlaybackLifetime {
        expires_at,
        shutdown: None,
    };
    let body = Body::from_stream(stream);
    Ok((status, Extension(lifetime), resp_headers, body).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vod_range_ignores_unknown_unit_and_multirange_per_rfc9110() {
        assert_eq!(
            parse_single_byte_range(Some("items=0-5"), 100),
            ParsedRange::Full
        );
        assert_eq!(
            parse_single_byte_range(Some("bytes=0-10, 20-30"), 100),
            ParsedRange::Full
        );
        assert_eq!(
            parse_single_byte_range(Some("bytes=20-10"), 100),
            ParsedRange::Full
        );
        assert_eq!(
            parse_single_byte_range(Some("BYTES=10-19"), 100),
            ParsedRange::Partial { start: 10, end: 19 }
        );
        assert_eq!(
            parse_single_byte_range(Some("bytes=100-120"), 100),
            ParsedRange::Unsatisfiable
        );
        assert_eq!(
            parse_single_byte_range(Some("bytes=-0"), 100),
            ParsedRange::Unsatisfiable
        );
    }
}
