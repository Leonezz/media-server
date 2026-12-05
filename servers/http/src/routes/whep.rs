use std::collections::HashMap;

use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use server_utils::{
    auth::{AuthAction, AuthProtocol, AuthRequest},
    contracts::webrtc::WhepPlayRequest,
};

use crate::{
    routes::{
        observability::WebRtcSignalingObs,
        whip::{
            RawSdpBody, build_error_response, build_sdp_created_response, check_webrtc_auth,
            extract_auth_credential, map_signaling_error,
        },
    },
    server::HttpServerContext,
};

/// `POST /webrtc/v1/whep/{app}/{stream}`
pub(crate) async fn serve_path(
    State(ctx): State<HttpServerContext>,
    Path((app, stream)): Path<(String, String)>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
    RawSdpBody(offer_sdp): RawSdpBody,
) -> Response {
    handle_whep(ctx, app, stream, params, headers, offer_sdp).await
}

/// `POST /webrtc/v1/whep?app=<app>&stream=<stream>`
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
    handle_whep(ctx, app, stream, params, headers, offer_sdp).await
}

async fn handle_whep(
    ctx: HttpServerContext,
    app: String,
    stream_name: String,
    query_params: HashMap<String, String>,
    headers: HeaderMap,
    offer_sdp: String,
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
            build_sdp_created_response(
                &resp.session_id,
                &resp.etag,
                resp.answer_sdp,
                &ctx.ice_servers,
            )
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
