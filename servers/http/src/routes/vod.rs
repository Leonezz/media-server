//! Local VOD file serving with admission control, symlink containment, and RFC 9110 Range support.

use std::io::{self, SeekFrom};

use axum::{
    Extension,
    body::Body,
    extract::{FromRequestParts, State},
    http::{Method, StatusCode, header, request::Parts},
    response::{IntoResponse, Response},
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, Take};
use tokio_util::bytes::Bytes;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use server_utils::{
    auth::{AuthProtocol, AuthorizedRequest, PlayIntent},
    params::{ParamError, decode_segment, parse_playback},
};
use stream_types::StreamIdentifier;

use crate::{
    errors::{HttpServerError, HttpServerResult},
    server::HttpServerContext,
    sessions::{GrantDeadline, PlaybackLifetime, vod::is_safe_vod_name},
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

// Let the filesystem enforce its own name limits. Keep other disk failures
// on the typed HTTP error path, without exposing user-supplied file names.
#[track_caller]
fn lookup<T>(result: io::Result<T>, stage: &'static str) -> HttpServerResult<T> {
    match result {
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Err(StatusCode::NOT_FOUND.into())
        }
        Err(e) if e.kind() == io::ErrorKind::InvalidFilename => Err(StatusCode::BAD_REQUEST.into()),
        other => other.ctx(HttpServerError::VodFile, |e| {
            frame!("vod.lookup", stage).with_reason(e.diagnostic())
        }),
    }
}

async fn read_chunk<R: AsyncRead + Unpin>(reader: &mut Take<R>) -> io::Result<Option<Bytes>> {
    if reader.limit() == 0 {
        return Ok(None);
    }
    let mut buf = vec![0u8; reader.limit().min(VOD_CHUNK_BYTES as u64) as usize];
    let n = reader.read(&mut buf).await?;
    if n == 0 {
        // A short file cannot fulfill the representation or byte range
        // announced in Content-Length, even though the underlying read succeeded.
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    buf.truncate(n);
    Ok(Some(Bytes::from(buf)))
}

// Headers have already been accepted when the body is polled. Disk errors
// cannot reach HttpServerError::into_response from here, so report them once
// at the read boundary and let the transport terminate the incomplete body.
fn vod_body<R: AsyncRead + Unpin + Send + 'static>(
    limited: Take<R>,
    expires_at: Option<tokio::time::Instant>,
) -> Body {
    Body::from_stream(futures::stream::try_unfold(
        (limited, GrantDeadline::new(expires_at)),
        |(mut reader, mut expiry)| async move {
            if reader.limit() == 0 {
                return Ok::<_, HttpServerError>(None);
            }
            let chunk = expiry
                .run(read_chunk(&mut reader))
                .await
                .ok_or(StatusCode::FORBIDDEN)?
                .ctx(HttpServerError::VodFile, |e| {
                    frame!("vod.read", remaining = reader.limit()).with_reason(e.diagnostic())
                })
                .inspect_err(|error| {
                    yams_diagnostics::log_failure!(
                        ERROR,
                        "http.vod_body",
                        error,
                        error.reason(),
                        "VOD response body terminated"
                    );
                })?;
            Ok(chunk.map(|chunk| (chunk, (reader, expiry))))
        },
    ))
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

    let canonical = lookup(tokio::fs::canonicalize(&candidate).await, "canonicalize")?;
    if !canonical.starts_with(manager.canonical_root()) {
        return Err(StatusCode::NOT_FOUND.into());
    }

    let mut file = lookup(tokio::fs::File::open(&canonical).await, "open")?;
    let meta = lookup(file.metadata().await, "metadata")?;
    if !meta.is_file() {
        return Err(StatusCode::NOT_FOUND.into());
    }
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
            .ctx(HttpServerError::VodFile, |e| {
                frame!("vod.seek").with_reason(e.diagnostic())
            })?;
    }
    let expires_at = vod_req.request.grant().expires_at;
    let body = vod_body(file.take(len), expires_at);
    let lifetime = PlaybackLifetime {
        expires_at,
        shutdown: None,
    };
    Ok((status, Extension(lifetime), resp_headers, body).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_distinguishes_missing_and_invalid_paths_from_disk_errors() {
        use yams_diagnostics::{DiagnosticReport, find_source};
        for kind in [io::ErrorKind::NotFound, io::ErrorKind::NotADirectory] {
            let e = lookup::<()>(Err(kind.into()), "open").unwrap_err();
            assert_eq!(e.status(), StatusCode::NOT_FOUND);
        }
        let e =
            lookup::<()>(Err(io::ErrorKind::InvalidFilename.into()), "canonicalize").unwrap_err();
        assert_eq!(e.status(), StatusCode::BAD_REQUEST);
        for kind in [io::ErrorKind::PermissionDenied, io::ErrorKind::InvalidInput] {
            let e = lookup::<()>(Err(kind.into()), "open").unwrap_err();
            assert_eq!(e.status(), StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(find_source::<io::Error>(&e).unwrap().kind(), kind);
        }
        let e = lookup::<()>(Err(io::Error::other("PRIVATE_VOD_PATH")), "metadata").unwrap_err();
        assert_eq!(e.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(find_source::<io::Error>(&e).is_some());
        let report = DiagnosticReport::capture(&e).to_string();
        assert!(report.contains("vod.lookup"));
        assert!(report.contains("metadata"));
        assert!(!report.contains("PRIVATE_VOD_PATH"));
    }

    #[tokio::test]
    async fn advertised_range_must_end_exactly_even_when_file_shrinks() {
        let mut reader = b"abcdef".as_slice().take(3);
        assert_eq!(read_chunk(&mut reader).await.unwrap().unwrap(), &b"abc"[..]);
        assert!(read_chunk(&mut reader).await.unwrap().is_none());
        let mut short = b"ab".as_slice().take(3);
        assert_eq!(read_chunk(&mut short).await.unwrap().unwrap(), &b"ab"[..]);
        assert_eq!(
            read_chunk(&mut short).await.unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[tokio::test]
    async fn committed_body_reports_a_truncated_file_once_and_distinguishes_expiry() {
        use http_body_util::BodyExt;

        let logs = yams_diagnostics::testing::LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(logs.writer())
            .finish();
        let _guard = yams_diagnostics::testing::set_default!(subscriber);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("PRIVATE_VOD_FILE");
        std::fs::write(&path, b"abc").unwrap();
        let file = tokio::fs::File::open(&path).await.unwrap();
        let response = Response::new(vod_body(file.take(3), None));
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(1)
            .unwrap();
        let mut body = response.into_body();
        assert_eq!(
            body.frame().await.unwrap().unwrap().into_data().unwrap(),
            &b"a"[..]
        );
        let error = body.frame().await.unwrap().unwrap_err();
        let source = yams_diagnostics::find_source::<io::Error>(&error).unwrap();
        assert_eq!(source.kind(), io::ErrorKind::UnexpectedEof);
        let mut expired = vod_body(b"abc".as_slice().take(3), Some(tokio::time::Instant::now()));
        let err = expired.frame().await.unwrap().unwrap_err();
        assert_eq!(
            yams_diagnostics::find_source::<HttpServerError>(&err)
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        let report = logs.contents();
        assert_eq!(
            report.matches("VOD response body terminated").count(),
            1,
            "{report}"
        );
        assert!(
            report.contains("io.unexpected_eof") && report.contains("remaining"),
            "{report}"
        );
        assert!(!report.contains("PRIVATE_VOD_FILE"));
    }

    #[tokio::test(start_paused = true)]
    async fn body_keeps_the_original_grant_deadline_after_the_first_chunk() {
        use http_body_util::BodyExt;
        use tokio::io::AsyncWriteExt;

        let (mut tx, rx) = tokio::io::duplex(8);
        let expiry = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut body = vod_body(rx.take(2), Some(expiry));
        tx.write_all(b"a").await.unwrap();
        assert_eq!(
            body.frame().await.unwrap().unwrap().into_data().unwrap(),
            &b"a"[..]
        );
        // The file is still open but the next read is pending.
        let error = body.frame().await.unwrap().unwrap_err();
        assert!(tokio::time::Instant::now() >= expiry);
        assert_eq!(
            yams_diagnostics::find_source::<HttpServerError>(&error)
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        assert!(body.frame().await.is_none());
    }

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
