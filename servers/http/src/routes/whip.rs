use std::collections::HashMap;

use axum::{
    extract::{FromRequest, Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use server_utils::contracts::webrtc::{WebRtcDeleteSessionRequest, WhipPublishRequest};

use crate::{errors::HttpServerError, server::HttpServerContext};

/// Raw `application/sdp` request body extractor (accepts optional charset parameter).
#[derive(Debug)]
pub(crate) struct RawSdpBody(pub String);

impl<S> FromRequest<S> for RawSdpBody
where
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request(req: axum::extract::Request, state: &S) -> Result<Self, Self::Rejection> {
        let content_type = req
            .headers()
            .get(header::CONTENT_TYPE)
            .ok_or_else(|| {
                HttpServerError::InvalidRequestPayloadType(
                    "expect application/sdp but no Content-Type header found".to_string(),
                )
                .into_response()
            })?
            .to_str()
            .map_err(|e| {
                HttpServerError::BadRequest(format!("invalid Content-Type header: {}", e))
                    .into_response()
            })?
            .to_ascii_lowercase();

        let mime = content_type.split(';').next().unwrap_or("").trim();
        if mime != "application/sdp" {
            return Err(HttpServerError::InvalidRequestPayloadType(format!(
                "expect application/sdp, got {}",
                content_type
            ))
            .into_response());
        }

        let bytes = axum::body::Bytes::from_request(req, state)
            .await
            .map_err(IntoResponse::into_response)?;
        let sdp = String::from_utf8(bytes.to_vec()).map_err(|e| {
            HttpServerError::BadRequest(format!("invalid UTF-8 in SDP body: {}", e)).into_response()
        })?;
        Ok(Self(sdp))
    }
}

pub(crate) fn apply_cors_headers(headers: &mut HeaderMap) {
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("POST, DELETE, PATCH, OPTIONS"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Content-Type, Authorization, If-Match"),
    );
    headers.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static("Location, ETag"),
    );
}

pub(crate) fn build_sdp_created_response(
    session_id: &str,
    etag: &str,
    answer_sdp: String,
) -> Response {
    let mut resp = (StatusCode::CREATED, answer_sdp).into_response();
    let headers = resp.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/sdp"),
    );
    if let Ok(loc) = HeaderValue::from_str(&format!("/webrtc/v1/resource/{}", session_id)) {
        headers.insert(header::LOCATION, loc);
    }
    if let Ok(et) = HeaderValue::from_str(&format!("\"{}\"", etag)) {
        headers.insert(header::ETAG, et);
    }
    apply_cors_headers(headers);
    resp
}

pub(crate) fn build_error_response(status: StatusCode, msg: String) -> Response {
    let mut resp = (status, msg).into_response();
    apply_cors_headers(resp.headers_mut());
    resp
}

/// `POST /webrtc/v1/whip/{app}/{stream}`
pub(crate) async fn serve_path(
    State(ctx): State<HttpServerContext>,
    Path((app, stream)): Path<(String, String)>,
    Query(params): Query<HashMap<String, String>>,
    RawSdpBody(offer_sdp): RawSdpBody,
) -> Response {
    handle_whip(ctx, app, stream, params, offer_sdp).await
}

/// `POST /webrtc/v1/whip?app=<app>&stream=<stream>` (OBS compatibility)
pub(crate) async fn serve_query(
    State(ctx): State<HttpServerContext>,
    Query(mut params): Query<HashMap<String, String>>,
    RawSdpBody(offer_sdp): RawSdpBody,
) -> Response {
    let Some(app) = params.remove("app") else {
        return build_error_response(
            StatusCode::BAD_REQUEST,
            "missing required query parameter: app".to_string(),
        );
    };
    let Some(stream) = params.remove("stream") else {
        return build_error_response(
            StatusCode::BAD_REQUEST,
            "missing required query parameter: stream".to_string(),
        );
    };
    handle_whip(ctx, app, stream, params, offer_sdp).await
}

async fn handle_whip(
    ctx: HttpServerContext,
    app: String,
    stream_name: String,
    query_params: HashMap<String, String>,
    offer_sdp: String,
) -> Response {
    let stream_key = format!("{app}/{stream_name}");
    let req = WhipPublishRequest {
        app,
        stream_name,
        offer_sdp,
        query_params,
    };
    match ctx.service_bus.request(req).await {
        Ok(Ok(resp)) => {
            observability::counter!(
                "yams.webrtc.signaling_requests_total",
                "endpoint" => "whip",
                "status" => "201"
            )
            .increment(1);
            observability::obs_event!(
                info,
                node = %resp.session_id,
                stream = %stream_key,
                domain = "webrtc",
                kind = "signaling.offer_accepted",
                endpoint = "whip",
                etag = %resp.etag,
            );
            build_sdp_created_response(&resp.session_id, &resp.etag, resp.answer_sdp)
        }
        Ok(Err(err)) => {
            observability::counter!(
                "yams.webrtc.signaling_requests_total",
                "endpoint" => "whip",
                "status" => "400"
            )
            .increment(1);
            observability::obs_event!(
                warn,
                stream = %stream_key,
                domain = "webrtc",
                kind = "signaling.rejected",
                endpoint = "whip",
                status = 400_u64,
                reason = %err,
            );
            build_error_response(StatusCode::BAD_REQUEST, err)
        }
        Err(err) => {
            observability::counter!(
                "yams.webrtc.signaling_requests_total",
                "endpoint" => "whip",
                "status" => "503"
            )
            .increment(1);
            build_error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("webrtc service unavailable: {}", err),
            )
        }
    }
}

/// `DELETE /webrtc/v1/resource/{session_id}`
pub(crate) async fn delete_resource(
    State(ctx): State<HttpServerContext>,
    Path(session_id): Path<String>,
) -> Response {
    let req = WebRtcDeleteSessionRequest {
        session_id: session_id.clone(),
    };
    match ctx.service_bus.request(req).await {
        Ok(resp) if resp.deleted => {
            observability::counter!(
                "yams.webrtc.signaling_requests_total",
                "endpoint" => "delete",
                "status" => "200"
            )
            .increment(1);
            observability::obs_event!(
                info,
                node = %session_id,
                domain = "webrtc",
                kind = "signaling.deleted",
            );
            let mut r = StatusCode::OK.into_response();
            apply_cors_headers(r.headers_mut());
            r
        }
        Ok(_) => {
            observability::counter!(
                "yams.webrtc.signaling_requests_total",
                "endpoint" => "delete",
                "status" => "404"
            )
            .increment(1);
            build_error_response(StatusCode::NOT_FOUND, "session not found".to_string())
        }
        Err(err) => build_error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("webrtc service unavailable: {}", err),
        ),
    }
}

/// `PATCH /webrtc/v1/resource/{session_id}` (RFC 9725 non-trickle server returns 405)
pub(crate) async fn patch_resource() -> Response {
    let mut resp = StatusCode::METHOD_NOT_ALLOWED.into_response();
    resp.headers_mut()
        .insert(header::ALLOW, HeaderValue::from_static("DELETE, OPTIONS"));
    apply_cors_headers(resp.headers_mut());
    resp
}

/// `OPTIONS /webrtc/v1/{*path}` CORS preflight
pub(crate) async fn cors_preflight() -> Response {
    let mut resp = StatusCode::NO_CONTENT.into_response();
    apply_cors_headers(resp.headers_mut());
    resp
}
