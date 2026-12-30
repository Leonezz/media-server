use ice_formats::IceServerConfig;
use server_utils::auth::{AuthError, AuthorizedRequest, Grant, Intent};
use std::time::Duration;
use webrtc_signaling::{
    WebRtcDeleteSessionRequest, WebRtcPatchPayload, WebRtcPatchSessionRequest,
    WebRtcPatchSessionResponse, WhipPublishRequest,
};

use axum::{
    body::{Body, Bytes, to_bytes},
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use iana_formats::media_types::{
    MIME_APPLICATION_SDP, MIME_APPLICATION_TRICKLE_ICE_SDPFRAG, mime_matches,
};

use yams_diagnostics::{ResultExt, frame, reason};

use crate::{
    errors::{HttpServerError, HttpServerResult, signaling_status},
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
        .ctx(HttpServerError::SignalingBody, |_| {
            frame!("webrtc.body", limit, timeout_secs = 10)
        })?
        .ctx(HttpServerError::SignalingBody, |_| {
            frame!("webrtc.body", limit)
        })
}

async fn read_sdp(body: Body) -> HttpServerResult<String> {
    let bytes = bounded_body(body, MAX_SDP_BYTES).await?;
    String::from_utf8(bytes.to_vec()).ctx(HttpServerError::SignalingBody, |e| {
        frame!(
            "webrtc.sdp",
            bytes = bytes.len(),
            offset = e.utf8_error().valid_up_to()
        )
        .with_reason(reason!("webrtc.invalid_utf8"))
    })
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

/// ICE hints are optional. A denied grant omits them. An unavailable
/// authorization service also needs an operator-visible diagnostic.
pub(super) fn ice_disclosure<T: Intent>(
    ctx: &HttpServerContext,
    authorization: &AuthorizedRequest<T>,
) -> Option<Grant> {
    if ctx.client_ice_servers.is_empty() {
        return None;
    }
    match ctx.auth.ice_disclosure(authorization) {
        Ok(grant) => Some(grant),
        Err(error @ AuthError::Unavailable { .. }) => {
            yams_diagnostics::log_failure!(
                WARN,
                "http.ice_disclosure",
                &error,
                error.reason(),
                "Could not authorize optional ICE server hints"
            );
            None
        }
        Err(_) => None,
    }
}

#[tracing::instrument(target = "yams.span", name = "whip.offer", skip_all)]
pub(crate) async fn serve(
    State(ctx): State<HttpServerContext>,
    Whip(authorization): Whip,
    req: Request,
) -> HttpServerResult<Response> {
    let offer_sdp = read_offer(req).await?.ok_or(StatusCode::BAD_REQUEST)?;
    let stream_key = authorization.payload().stream.to_string();
    let disclosure = ice_disclosure(&ctx, &authorization);
    let req = WhipPublishRequest {
        authorization,
        offer_sdp,
    };
    let mut handoff = ctx
        .signaling
        .as_ref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?
        .publish(req)
        .await
        .inspect_err(|err| {
            let status = signaling_status(err);
            WebRtcSignalingObs::on_offer_rejected(&ctx.observability, "whip", &stream_key, status);
        })?;
    let (response, lease) = handoff.take_reply()?;
    let http = build_sdp_created_response(
        &response.session_id,
        &response.etag,
        lease.body(response.answer_sdp),
        if disclosure.is_some_and(|grant| !grant.is_expired()) {
            &ctx.client_ice_servers
        } else {
            &[]
        },
    )?;
    handoff.claim()?;
    WebRtcSignalingObs::on_offer_accepted(
        &ctx.observability,
        "whip",
        &stream_key,
        &response.session_id,
    );
    Ok(http)
}

pub(crate) async fn delete_resource(
    State(ctx): State<HttpServerContext>,
    Resource(authorization, decision): Resource,
) -> HttpServerResult<StatusCode> {
    let session_id = authorization.payload().session_id.clone();
    let response = ctx
        .signaling
        .as_ref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?
        .delete(WebRtcDeleteSessionRequest {
            authorization,
            decision,
        })
        .await?;
    Ok(if response.deleted {
        WebRtcSignalingObs::on_deleted(&ctx.observability, &session_id);
        StatusCode::OK
    } else {
        StatusCode::NOT_FOUND
    })
}

/// RFC 9110 §§5.2–5.3 and 13.1.1. Combine field lines in wire order.
/// The ICE validator owns list syntax, including commas inside opaque tags.
fn ice_if_match(headers: &HeaderMap) -> HttpServerResult<Option<String>> {
    let mut lines = headers.get_all(header::IF_MATCH).iter();
    let Some(first) = lines.next() else {
        return Ok(None);
    };
    let mut value = first
        .to_str()
        .map_err(|_| StatusCode::BAD_REQUEST)?
        .to_owned();
    for line in lines {
        value.push_str(", ");
        value.push_str(line.to_str().map_err(|_| StatusCode::BAD_REQUEST)?);
    }
    Ok(Some(value))
}

pub(crate) async fn patch_resource(
    State(ctx): State<HttpServerContext>,
    Resource(authorization, decision): Resource,
    req: Request,
) -> HttpServerResult<Response> {
    let ct = single_header(req.headers(), header::CONTENT_TYPE)?
        .ok_or(StatusCode::UNSUPPORTED_MEDIA_TYPE)?;
    let (if_match, payload, kind) = if mime_matches(ct, MIME_APPLICATION_TRICKLE_ICE_SDPFRAG) {
        (
            ice_if_match(req.headers())?,
            WebRtcPatchPayload::TrickleIceSdpFrag(read_sdp(req.into_body()).await?),
            "trickle_ice",
        )
    } else if mime_matches(ct, MIME_APPLICATION_SDP) {
        (
            single_header(req.headers(), header::IF_MATCH)?.map(str::to_owned),
            WebRtcPatchPayload::AnswerSdp(read_sdp(req.into_body()).await?),
            "whep_answer",
        )
    } else {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE.into());
    };
    let session_id = authorization.payload().session_id.clone();
    let req = WebRtcPatchSessionRequest {
        authorization,
        decision,
        if_match,
        payload,
    };
    let reply = ctx
        .signaling
        .as_ref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?
        .patch(req)
        .await
        .inspect_err(|err| {
            let status = signaling_status(err);
            WebRtcSignalingObs::on_patched(&ctx.observability, &session_id, status, kind);
        })?;
    match reply {
        WebRtcPatchSessionResponse::NoContent => {
            WebRtcSignalingObs::on_patched(
                &ctx.observability,
                &session_id,
                StatusCode::NO_CONTENT,
                kind,
            );
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        WebRtcPatchSessionResponse::IceRestart { sdpfrag, new_etag } => {
            WebRtcSignalingObs::on_patched(
                &ctx.observability,
                &session_id,
                StatusCode::OK,
                "ice_restart",
            );
            let mut response = sdpfrag.into_response();
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static(MIME_APPLICATION_TRICKLE_ICE_SDPFRAG),
            );
            set_etag(response.headers_mut(), &new_etag)?;
            Ok(response)
        }
    }
}

#[track_caller]
pub(super) fn signaling_header(field: &'static str, raw: &str) -> HttpServerResult<HeaderValue> {
    HeaderValue::from_str(raw).ctx(HttpServerError::SignalingHeader, |_| {
        frame!("http.signaling_header", field).with_reason(reason!("signaling.invalid_header"))
    })
}

fn set_etag(headers: &mut HeaderMap, tag: &str) -> HttpServerResult<()> {
    let etag = signaling_header("etag", &format!("\"{tag}\""))?;
    headers.insert(header::ETAG, etag);
    Ok(())
}

fn apply_ice_server_link_headers(
    headers: &mut HeaderMap,
    ice_servers: &[IceServerConfig],
) -> HttpServerResult<()> {
    for server in ice_servers {
        let mut val = signaling_header("link", &server.to_link_header_value())?;
        val.set_sensitive(true);
        headers.append(header::LINK, val);
    }
    Ok(())
}

pub(super) fn build_sdp_created_response(
    session_id: &str,
    etag: &str,
    sdp: Bytes,
    ice_servers: &[IceServerConfig],
) -> HttpServerResult<Response> {
    let mut resp = (StatusCode::CREATED, sdp).into_response();
    let headers = resp.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(MIME_APPLICATION_SDP),
    );
    let loc = signaling_header("location", &format!("/webrtc/v1/resource/{session_id}"))?;
    headers.insert(header::LOCATION, loc);
    set_etag(headers, etag)?;
    apply_ice_server_link_headers(headers, ice_servers)?;
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    Ok(resp)
}

pub(crate) async fn discover_ice(
    State(ctx): State<HttpServerContext>,
    req: Request,
) -> HttpServerResult<Response> {
    use server_utils::auth::{AuthProtocol, DiscoverIce};
    let (parts, _) = req.into_parts();
    let mut resp = StatusCode::NO_CONTENT.into_response();
    let protocol = if parts.uri.path().starts_with("/webrtc/v1/whip/") {
        AuthProtocol::Whip
    } else {
        AuthProtocol::Whep
    };
    let stream = super::media::stream_target(&parts, "")?;
    let _access = super::media::admit(&parts, &ctx, protocol, DiscoverIce { stream }).await?;
    apply_ice_server_link_headers(resp.headers_mut(), &ctx.client_ice_servers)?;
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    Ok(resp)
}
