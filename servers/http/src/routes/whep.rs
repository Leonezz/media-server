use std::collections::HashMap;

use axum::{
    Json,
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use server_utils::{
    auth::{AuthAction, AuthProtocol, AuthRequest},
    contracts::webrtc::{WebRtcSelectLayerRequest, WhepPlayRequest},
};

use crate::{
    routes::{
        observability::WebRtcSignalingObs,
        whip::{
            OptionalSdpBody, apply_cors_headers, build_error_response, build_sdp_created_response,
            check_webrtc_auth, extract_auth_credential, map_signaling_error,
        },
    },
    server::HttpServerContext,
};

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SelectLayerBody {
    #[serde(alias = "layer", alias = "rid", alias = "encoding_id")]
    encoding_id: Option<String>,
}

/// `POST /webrtc/v1/whep/{app}/{stream}`
pub(crate) async fn serve_path(
    State(ctx): State<HttpServerContext>,
    Path((app, stream)): Path<(String, String)>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
    OptionalSdpBody(offer_sdp): OptionalSdpBody,
) -> Response {
    handle_whep(ctx, app, stream, params, headers, offer_sdp).await
}

/// `POST /webrtc/v1/whep?app=<app>&stream=<stream>`
pub(crate) async fn serve_query(
    State(ctx): State<HttpServerContext>,
    Query(mut params): Query<HashMap<String, String>>,
    headers: HeaderMap,
    OptionalSdpBody(offer_sdp): OptionalSdpBody,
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
    handle_whep(ctx, app, stream, params, headers, offer_sdp).await
}

async fn handle_whep(
    ctx: HttpServerContext,
    app: String,
    stream_name: String,
    query_params: HashMap<String, String>,
    headers: HeaderMap,
    offer_sdp: Option<String>,
) -> Response {
    let auth_req = AuthRequest::new(AuthProtocol::Whep, AuthAction::Play)
        .with_stream(app.clone(), stream_name.clone())
        .with_credential(extract_auth_credential(&headers, &query_params))
        .with_query_params(query_params.clone());
    if let Err(resp) = check_webrtc_auth(&ctx, auth_req).await {
        return resp;
    }

    let stream_key = format!("{app}/{stream_name}");
    let req = WhepPlayRequest {
        app,
        stream_name,
        offer_sdp,
        query_params,
    };
    match ctx.service_bus.request(req).await {
        Ok(Ok(resp)) => {
            WebRtcSignalingObs::on_offer_accepted(
                "whep",
                &stream_key,
                &resp.session_id,
                &resp.etag,
            );
            let mut http_resp = build_sdp_created_response(
                &resp.session_id,
                &resp.etag,
                resp.sdp,
                &ctx.ice_servers,
            );
            if resp.has_simulcast
                && let Ok(val) = HeaderValue::from_str(&format!(
                    "</webrtc/v1/resource/{}/layer>; rel=\"urn:ietf:params:whep:ext:core:layer\"",
                    resp.session_id
                ))
            {
                http_resp.headers_mut().append(header::LINK, val);
            }
            http_resp
        }
        Ok(Err(err)) => {
            let (status, msg) = map_signaling_error(err);
            WebRtcSignalingObs::on_offer_rejected("whep", &stream_key, status, &msg);
            build_error_response(status, msg)
        }
        Err(err) => {
            WebRtcSignalingObs::on_service_unavailable("whep");
            build_error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("webrtc service unavailable: {}", err),
            )
        }
    }
}

/// `POST` / `PATCH /webrtc/v1/resource/{session_id}/layer` (`draft-murillo-whep-layer-selection`)
pub(crate) async fn select_layer(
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

    let parsed: SelectLayerBody = if body.is_empty() {
        SelectLayerBody::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(err) => {
                return build_error_response(
                    StatusCode::BAD_REQUEST,
                    format!("invalid layer selection JSON payload: {}", err),
                );
            }
        }
    };
    let encoding_id = parsed
        .encoding_id
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"));

    dispatch_layer_selection(&ctx, session_id, encoding_id).await
}

/// `DELETE /webrtc/v1/resource/{session_id}/layer` (resets layer selection to automatic mode)
pub(crate) async fn reset_layer(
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

    dispatch_layer_selection(&ctx, session_id, None).await
}

async fn dispatch_layer_selection(
    ctx: &HttpServerContext,
    session_id: String,
    encoding_id: Option<String>,
) -> Response {
    let req = WebRtcSelectLayerRequest {
        session_id,
        encoding_id,
    };
    match ctx.service_bus.request(req).await {
        Ok(Ok(resp)) => {
            let mut http_resp = (StatusCode::OK, Json(resp)).into_response();
            apply_cors_headers(http_resp.headers_mut());
            http_resp
        }
        Ok(Err(err)) => {
            let (status, msg) = map_signaling_error(err);
            build_error_response(status, msg)
        }
        Err(err) => build_error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("webrtc service unavailable: {}", err),
        ),
    }
}
