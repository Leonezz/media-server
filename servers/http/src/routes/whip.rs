use std::time::Duration;

use axum::{
    body::{Body, Bytes, to_bytes},
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use iana_formats::media_types::{
    MIME_APPLICATION_SDP, MIME_APPLICATION_TRICKLE_ICE_SDPFRAG, mime_matches,
};
use server_utils::contracts::webrtc::{
    IceServerConfig, WebRtcDeleteSessionRequest, WebRtcPatchPayload, WebRtcPatchSessionRequest,
    WebRtcPatchSessionResponse, WhipPublishRequest,
};

use crate::{
    errors::{HttpServerResult, signaling_status},
    server::HttpServerContext,
};

use super::{
    media::{Resource, Whip, single_header},
    observability::WebRtcSignalingObs,
};

const MAX_SDP_BYTES: usize = 1024 * 1024;

pub(super) async fn bounded_body(body: Body, limit: usize) -> HttpServerResult<Bytes> {
    tokio::time::timeout(Duration::from_secs(10), to_bytes(body, limit))
        .await
        .map_err(|_| StatusCode::REQUEST_TIMEOUT)?
        .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE.into())
}

async fn read_sdp(body: Body) -> HttpServerResult<String> {
    let bytes = bounded_body(body, MAX_SDP_BYTES).await?;
    String::from_utf8(bytes.to_vec()).map_err(|_| StatusCode::BAD_REQUEST.into())
}

/// WHEP also supports an empty POST without a Content-Type (server offer).
pub(super) async fn read_offer(req: Request) -> HttpServerResult<Option<String>> {
    let content_type = single_header(req.headers(), header::CONTENT_TYPE)?;
    let has_type = content_type.is_some();
    if content_type.is_some_and(|ct| !mime_matches(ct, MIME_APPLICATION_SDP)) {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE.into());
    }
    let sdp = read_sdp(req.into_body()).await?;
    if sdp.is_empty() {
        return Ok(None);
    }
    if !has_type {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE.into());
    }
    Ok(Some(sdp))
}

pub(crate) async fn serve(
    State(ctx): State<HttpServerContext>,
    Whip(authorization): Whip,
    req: Request,
) -> HttpServerResult<Response> {
    let offer_sdp = read_offer(req).await?.ok_or(StatusCode::BAD_REQUEST)?;
    let stream_key = authorization.payload().stream.to_string();
    let req = WhipPublishRequest {
        authorization,
        offer_sdp,
    };
    let response = ctx
        .service_bus
        .request(req)
        .await
        .map_err(|_| {
            WebRtcSignalingObs::on_service_unavailable("whip");
            StatusCode::SERVICE_UNAVAILABLE
        })?
        .map_err(|err| {
            let status = signaling_status(err);
            WebRtcSignalingObs::on_offer_rejected("whip", &stream_key, status);
            status
        })?;
    WebRtcSignalingObs::on_offer_accepted("whip", &stream_key, &response.session_id);
    Ok(build_sdp_created_response(
        &response.session_id,
        &response.etag,
        response.answer_sdp,
        &ctx.ice_servers,
    ))
}

pub(crate) async fn delete_resource(
    State(ctx): State<HttpServerContext>,
    Resource(authorization): Resource,
) -> HttpServerResult<StatusCode> {
    let session_id = authorization.payload().session_id.clone();
    let response = ctx
        .service_bus
        .request(WebRtcDeleteSessionRequest { authorization })
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .map_err(signaling_status)?;
    WebRtcSignalingObs::on_deleted(&session_id, response.deleted);
    Ok(if response.deleted {
        StatusCode::OK
    } else {
        StatusCode::NOT_FOUND
    })
}

pub(crate) async fn patch_resource(
    State(ctx): State<HttpServerContext>,
    Resource(authorization): Resource,
    req: Request,
) -> HttpServerResult<Response> {
    let if_match = single_header(req.headers(), header::IF_MATCH)?.map(str::to_owned);
    let ct = single_header(req.headers(), header::CONTENT_TYPE)?
        .ok_or(StatusCode::UNSUPPORTED_MEDIA_TYPE)?;
    let (payload, kind) = if mime_matches(ct, MIME_APPLICATION_TRICKLE_ICE_SDPFRAG) {
        (
            WebRtcPatchPayload::TrickleIceSdpFrag(read_sdp(req.into_body()).await?),
            "trickle_ice",
        )
    } else if mime_matches(ct, MIME_APPLICATION_SDP) {
        (
            WebRtcPatchPayload::AnswerSdp(read_sdp(req.into_body()).await?),
            "whep_answer",
        )
    } else {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE.into());
    };
    let session_id = authorization.payload().session_id.clone();
    let req = WebRtcPatchSessionRequest {
        authorization,
        if_match,
        payload,
    };
    let reply = ctx
        .service_bus
        .request(req)
        .await
        .map_err(|_| {
            WebRtcSignalingObs::on_service_unavailable("patch");
            StatusCode::SERVICE_UNAVAILABLE
        })?
        .map_err(|err| {
            let status = signaling_status(err);
            WebRtcSignalingObs::on_patched(&session_id, status, kind);
            status
        })?;
    match reply {
        WebRtcPatchSessionResponse::NoContent => {
            WebRtcSignalingObs::on_patched(&session_id, StatusCode::NO_CONTENT, kind);
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        WebRtcPatchSessionResponse::IceRestart { sdpfrag, new_etag } => {
            WebRtcSignalingObs::on_patched(&session_id, StatusCode::OK, "ice_restart");
            let mut response = sdpfrag.into_response();
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static(MIME_APPLICATION_TRICKLE_ICE_SDPFRAG),
            );
            set_etag(response.headers_mut(), &new_etag);
            Ok(response)
        }
    }
}

fn set_etag(headers: &mut HeaderMap, tag: &str) {
    if let Ok(etag) = HeaderValue::from_str(&format!("\"{tag}\"")) {
        headers.insert(header::ETAG, etag);
    }
}

fn apply_ice_server_link_headers(headers: &mut HeaderMap, ice_servers: &[IceServerConfig]) {
    for server in ice_servers {
        if let Ok(val) = HeaderValue::from_str(&server.to_link_header_value()) {
            headers.append(header::LINK, val);
        }
    }
}

pub(super) fn build_sdp_created_response(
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
    if let Ok(loc) = HeaderValue::from_str(&format!("/webrtc/v1/resource/{session_id}")) {
        headers.insert(header::LOCATION, loc);
    }
    set_etag(headers, etag);
    apply_ice_server_link_headers(headers, ice_servers);
    resp
}

pub(crate) async fn cors_preflight(State(ctx): State<HttpServerContext>) -> Response {
    let mut resp = StatusCode::NO_CONTENT.into_response();
    apply_ice_server_link_headers(resp.headers_mut(), &ctx.ice_servers);
    resp
}
