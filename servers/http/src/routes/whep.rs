use std::collections::HashMap;

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::Response,
};
use server_utils::contracts::webrtc::WhepPlayRequest;

use crate::{
    routes::whip::{RawSdpBody, build_error_response, build_sdp_created_response},
    server::HttpServerContext,
};

/// `POST /webrtc/v1/whep/{app}/{stream}`
pub(crate) async fn serve_path(
    State(ctx): State<HttpServerContext>,
    Path((app, stream)): Path<(String, String)>,
    Query(params): Query<HashMap<String, String>>,
    RawSdpBody(offer_sdp): RawSdpBody,
) -> Response {
    handle_whep(ctx, app, stream, params, offer_sdp).await
}

/// `POST /webrtc/v1/whep?app=<app>&stream=<stream>`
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
    handle_whep(ctx, app, stream, params, offer_sdp).await
}

async fn handle_whep(
    ctx: HttpServerContext,
    app: String,
    stream_name: String,
    query_params: HashMap<String, String>,
    offer_sdp: String,
) -> Response {
    let stream_key = format!("{app}/{stream_name}");
    let req = WhepPlayRequest {
        app,
        stream_name,
        offer_sdp,
        query_params,
    };
    match ctx.service_bus.request(req).await {
        Ok(Ok(resp)) => {
            observability::counter!(
                "yams.webrtc.signaling_requests_total",
                "endpoint" => "whep",
                "status" => "201"
            )
            .increment(1);
            observability::obs_event!(
                info,
                node = %resp.session_id,
                stream = %stream_key,
                domain = "webrtc",
                kind = "signaling.offer_accepted",
                endpoint = "whep",
                etag = %resp.etag,
            );
            build_sdp_created_response(&resp.session_id, &resp.etag, resp.answer_sdp)
        }
        Ok(Err(err)) => {
            let status = if err.to_ascii_lowercase().contains("not found") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::BAD_REQUEST
            };
            let code_str = if status == StatusCode::NOT_FOUND {
                "404"
            } else {
                "400"
            };
            observability::counter!(
                "yams.webrtc.signaling_requests_total",
                "endpoint" => "whep",
                "status" => code_str
            )
            .increment(1);
            observability::obs_event!(
                warn,
                stream = %stream_key,
                domain = "webrtc",
                kind = "signaling.rejected",
                endpoint = "whep",
                status = status.as_u16() as u64,
                reason = %err,
            );
            build_error_response(status, err)
        }
        Err(err) => {
            observability::counter!(
                "yams.webrtc.signaling_requests_total",
                "endpoint" => "whep",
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
