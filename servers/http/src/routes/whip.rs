use std::collections::HashMap;

use axum::{
    body::Bytes,
    extract::{FromRequest, Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use iana_formats::media_types::{
    MIME_APPLICATION_SDP, MIME_APPLICATION_TRICKLE_ICE_SDPFRAG, mime_matches, strip_mime_parameters,
};
use server_utils::{
    auth::{AuthAction, AuthCredential, AuthDecision, AuthProtocol, AuthRequest},
    contracts::webrtc::{
        IceServerConfig, WebRtcDeleteSessionRequest, WebRtcPatchPayload, WebRtcPatchSessionRequest,
        WebRtcPatchSessionResponse, WebRtcSignalingError, WhipPublishRequest,
    },
};

use crate::{
    errors::HttpServerError, routes::observability::WebRtcSignalingObs, server::HttpServerContext,
};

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
                HttpServerError::InvalidRequestPayloadType(format!(
                    "expect {} but no Content-Type header found",
                    MIME_APPLICATION_SDP
                ))
                .into_response()
            })?
            .to_str()
            .map_err(|e| {
                HttpServerError::BadRequest(format!("invalid Content-Type header: {}", e))
                    .into_response()
            })?;

        if !mime_matches(content_type, MIME_APPLICATION_SDP) {
            return Err(HttpServerError::InvalidRequestPayloadType(format!(
                "expect {}, got {}",
                MIME_APPLICATION_SDP, content_type
            ))
            .into_response());
        }

        let bytes = Bytes::from_request(req, state)
            .await
            .map_err(IntoResponse::into_response)?;
        let sdp = String::from_utf8(bytes.to_vec()).map_err(|e| {
            HttpServerError::BadRequest(format!("invalid UTF-8 in SDP body: {}", e)).into_response()
        })?;
        Ok(Self(sdp))
    }
}

/// Optional `application/sdp` request body extractor for WHEP (`draft-ietf-wish-whep` §4.1):
/// - Empty body -> `Ok(OptionalSdpBody(None))` (server-generated Offer mode)
/// - Non-empty body -> requires `Content-Type: application/sdp` -> `Ok(OptionalSdpBody(Some(sdp)))`
#[derive(Debug)]
pub(crate) struct OptionalSdpBody(pub Option<String>);

impl<S> FromRequest<S> for OptionalSdpBody
where
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request(req: axum::extract::Request, state: &S) -> Result<Self, Self::Rejection> {
        let content_type = req
            .headers()
            .get(header::CONTENT_TYPE)
            .map(|v| {
                v.to_str().map(|s| s.to_ascii_lowercase()).map_err(|e| {
                    HttpServerError::BadRequest(format!("invalid Content-Type header: {}", e))
                        .into_response()
                })
            })
            .transpose()?;

        let bytes = Bytes::from_request(req, state)
            .await
            .map_err(IntoResponse::into_response)?;

        if bytes.is_empty() {
            if let Some(ct) = content_type {
                let mime = strip_mime_parameters(&ct);
                if !mime.is_empty() && !mime.eq_ignore_ascii_case(MIME_APPLICATION_SDP) {
                    return Err(HttpServerError::InvalidRequestPayloadType(format!(
                        "expect {} or empty body, got {}",
                        MIME_APPLICATION_SDP, ct
                    ))
                    .into_response());
                }
            }
            return Ok(Self(None));
        }

        let Some(ct) = content_type else {
            return Err(HttpServerError::InvalidRequestPayloadType(format!(
                "expect {} for non-empty WHEP body",
                MIME_APPLICATION_SDP
            ))
            .into_response());
        };
        if !mime_matches(&ct, MIME_APPLICATION_SDP) {
            return Err(HttpServerError::InvalidRequestPayloadType(format!(
                "expect {}, got {}",
                MIME_APPLICATION_SDP, ct
            ))
            .into_response());
        }

        let sdp = String::from_utf8(bytes.to_vec()).map_err(|e| {
            HttpServerError::BadRequest(format!("invalid UTF-8 in SDP body: {}", e)).into_response()
        })?;
        Ok(Self(Some(sdp)))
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
        HeaderValue::from_static("Location, ETag, Link"),
    );
}

pub(crate) fn apply_ice_server_link_headers(
    headers: &mut HeaderMap,
    ice_servers: &[IceServerConfig],
) {
    for server in ice_servers {
        let link = server.to_link_header_value();
        if let Ok(val) = HeaderValue::from_str(&link) {
            headers.append(header::LINK, val);
        }
    }
}

pub(crate) fn extract_auth_credential(
    headers: &HeaderMap,
    query_params: &HashMap<String, String>,
) -> AuthCredential {
    let auth_header = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    AuthCredential::from_header_or_query(auth_header, query_params)
}

pub(crate) async fn check_webrtc_auth(
    ctx: &HttpServerContext,
    req: AuthRequest,
) -> Result<(), Response> {
    match ctx.auth.authenticate(&req).await {
        AuthDecision::Allow => Ok(()),
        AuthDecision::Unauthorized { reason, challenge } => {
            let mut resp = (StatusCode::UNAUTHORIZED, reason).into_response();
            let challenge_val = challenge.as_deref().unwrap_or("Bearer");
            if let Ok(hv) = HeaderValue::from_str(challenge_val) {
                resp.headers_mut().insert(header::WWW_AUTHENTICATE, hv);
            }
            apply_cors_headers(resp.headers_mut());
            Err(resp)
        }
        AuthDecision::Forbidden { reason } => {
            Err(build_error_response(StatusCode::FORBIDDEN, reason))
        }
    }
}

pub(crate) fn map_signaling_error(err: WebRtcSignalingError) -> (StatusCode, String) {
    match err {
        WebRtcSignalingError::BadRequest(msg) => (StatusCode::BAD_REQUEST, msg),
        WebRtcSignalingError::NotFound(msg) => (StatusCode::NOT_FOUND, msg),
        WebRtcSignalingError::Conflict(msg) => (StatusCode::CONFLICT, msg),
        WebRtcSignalingError::PreconditionFailed(msg) => (StatusCode::PRECONDITION_FAILED, msg),
        WebRtcSignalingError::PreconditionRequired(msg) => (StatusCode::PRECONDITION_REQUIRED, msg),
        WebRtcSignalingError::Unavailable => (StatusCode::SERVICE_UNAVAILABLE, err.to_string()),
        WebRtcSignalingError::Internal(msg) => (StatusCode::INTERNAL_SERVER_ERROR, msg),
    }
}

pub(crate) fn build_sdp_created_response(
    session_id: &str,
    etag: &str,
    sdp: String,
    ice_servers: &[IceServerConfig],
) -> Response {
    let mut resp = (StatusCode::CREATED, sdp).into_response();
    let headers = resp.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(MIME_APPLICATION_SDP),
    );
    if let Ok(loc) = HeaderValue::from_str(&format!("/webrtc/v1/resource/{}", session_id)) {
        headers.insert(header::LOCATION, loc);
    }
    if let Ok(et) = HeaderValue::from_str(&format!("\"{}\"", etag)) {
        headers.insert(header::ETAG, et);
    }
    apply_ice_server_link_headers(headers, ice_servers);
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
    headers: HeaderMap,
    RawSdpBody(offer_sdp): RawSdpBody,
) -> Response {
    handle_whip(ctx, app, stream, params, headers, offer_sdp).await
}

/// `POST /webrtc/v1/whip?app=<app>&stream=<stream>` (OBS compatibility)
pub(crate) async fn serve_query(
    State(ctx): State<HttpServerContext>,
    Query(mut params): Query<HashMap<String, String>>,
    headers: HeaderMap,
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
    handle_whip(ctx, app, stream, params, headers, offer_sdp).await
}

async fn handle_whip(
    ctx: HttpServerContext,
    app: String,
    stream_name: String,
    query_params: HashMap<String, String>,
    headers: HeaderMap,
    offer_sdp: String,
) -> Response {
    let auth_req = AuthRequest::new(AuthProtocol::Whip, AuthAction::Publish)
        .with_stream(app.clone(), stream_name.clone())
        .with_credential(extract_auth_credential(&headers, &query_params))
        .with_query_params(query_params.clone());
    if let Err(resp) = check_webrtc_auth(&ctx, auth_req).await {
        return resp;
    }

    let stream_key = format!("{app}/{stream_name}");
    let req = WhipPublishRequest {
        app,
        stream_name,
        offer_sdp,
        query_params,
    };
    match ctx.service_bus.request(req).await {
        Ok(Ok(resp)) => {
            WebRtcSignalingObs::on_offer_accepted(
                "whip",
                &stream_key,
                &resp.session_id,
                &resp.etag,
            );
            build_sdp_created_response(
                &resp.session_id,
                &resp.etag,
                resp.answer_sdp,
                &ctx.ice_servers,
            )
        }
        Ok(Err(err)) => {
            let (status, msg) = map_signaling_error(err);
            WebRtcSignalingObs::on_offer_rejected("whip", &stream_key, status, &msg);
            build_error_response(status, msg)
        }
        Err(err) => {
            WebRtcSignalingObs::on_service_unavailable("whip");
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
    headers: HeaderMap,
) -> Response {
    let auth_req = AuthRequest::new(AuthProtocol::WebRtcResource, AuthAction::Manage)
        .with_resource_id(session_id.clone())
        .with_credential(extract_auth_credential(&headers, &HashMap::new()));
    if let Err(resp) = check_webrtc_auth(&ctx, auth_req).await {
        return resp;
    }

    let req = WebRtcDeleteSessionRequest {
        session_id: session_id.clone(),
    };
    match ctx.service_bus.request(req).await {
        Ok(resp) if resp.deleted => {
            WebRtcSignalingObs::on_deleted(&session_id, true);
            let mut r = StatusCode::OK.into_response();
            apply_cors_headers(r.headers_mut());
            r
        }
        Ok(_) => {
            WebRtcSignalingObs::on_deleted(&session_id, false);
            build_error_response(StatusCode::NOT_FOUND, "session not found".to_string())
        }
        Err(err) => build_error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("webrtc service unavailable: {}", err),
        ),
    }
}

/// `PATCH /webrtc/v1/resource/{session_id}`
/// - `application/trickle-ice-sdpfrag` -> Trickle ICE (`204 No Content`) or ICE Restart (`200 OK`)
/// - `application/sdp` -> WHEP Server-Offer Client Answer (`204 No Content`)
pub(crate) async fn patch_resource(
    State(ctx): State<HttpServerContext>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let auth_req = AuthRequest::new(AuthProtocol::WebRtcResource, AuthAction::Manage)
        .with_resource_id(session_id.clone())
        .with_credential(extract_auth_credential(&headers, &HashMap::new()));
    if let Err(resp) = check_webrtc_auth(&ctx, auth_req).await {
        return resp;
    }

    let Some(ct_raw) = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    else {
        return build_error_response(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "missing Content-Type header".to_string(),
        );
    };
    let mime = ct_raw
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    let body_str = match String::from_utf8(body.to_vec()) {
        Ok(s) => s,
        Err(e) => {
            return build_error_response(
                StatusCode::BAD_REQUEST,
                format!("invalid UTF-8 in PATCH body: {}", e),
            );
        }
    };

    let (payload, patch_kind) = if mime.eq_ignore_ascii_case(MIME_APPLICATION_TRICKLE_ICE_SDPFRAG) {
        (
            WebRtcPatchPayload::TrickleIceSdpFrag(body_str),
            "trickle_ice",
        )
    } else if mime.eq_ignore_ascii_case(MIME_APPLICATION_SDP) {
        (WebRtcPatchPayload::AnswerSdp(body_str), "whep_answer")
    } else {
        return build_error_response(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            format!(
                "expect {} or {}, got {}",
                MIME_APPLICATION_TRICKLE_ICE_SDPFRAG, MIME_APPLICATION_SDP, ct_raw
            ),
        );
    };

    let if_match = headers
        .get(header::IF_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    let req = WebRtcPatchSessionRequest {
        session_id: session_id.clone(),
        if_match,
        payload,
    };

    match ctx.service_bus.request(req).await {
        Ok(Ok(WebRtcPatchSessionResponse::NoContent)) => {
            WebRtcSignalingObs::on_patched(&session_id, StatusCode::NO_CONTENT, patch_kind);
            let mut r = StatusCode::NO_CONTENT.into_response();
            apply_cors_headers(r.headers_mut());
            r
        }
        Ok(Ok(WebRtcPatchSessionResponse::IceRestart { sdpfrag, new_etag })) => {
            WebRtcSignalingObs::on_patched(&session_id, StatusCode::OK, "ice_restart");
            let mut r = (StatusCode::OK, sdpfrag).into_response();
            let h = r.headers_mut();
            h.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static(MIME_APPLICATION_TRICKLE_ICE_SDPFRAG),
            );
            if let Ok(et) = HeaderValue::from_str(&format!("\"{}\"", new_etag)) {
                h.insert(header::ETAG, et);
            }
            apply_cors_headers(h);
            r
        }
        Ok(Err(err)) => {
            let (status, msg) = map_signaling_error(err);
            WebRtcSignalingObs::on_patched(&session_id, status, patch_kind);
            build_error_response(status, msg)
        }
        Err(err) => {
            WebRtcSignalingObs::on_service_unavailable("patch");
            build_error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("webrtc service unavailable: {}", err),
            )
        }
    }
}

/// `OPTIONS /webrtc/v1/{*path}` CORS preflight
pub(crate) async fn cors_preflight(State(ctx): State<HttpServerContext>) -> Response {
    let mut resp = StatusCode::NO_CONTENT.into_response();
    apply_ice_server_link_headers(resp.headers_mut(), &ctx.ice_servers);
    apply_cors_headers(resp.headers_mut());
    resp
}
