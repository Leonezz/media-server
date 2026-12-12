use axum::{
    Json,
    extract::{Request, State},
    http::{HeaderValue, StatusCode, header},
    response::Response,
};
use iana_formats::media_types::mime_matches;
use server_utils::{
    auth::{AuthorizedRequest, ResourceIntent},
    contracts::webrtc::{WebRtcSelectLayerRequest, WebRtcSelectLayerResponse, WhepPlayRequest},
};
use stream_types::{LayerId, LayerSelection};

use crate::{
    errors::{HttpServerResult, signaling_status},
    server::HttpServerContext,
};

use super::{
    media::{Resource, Whep, single_header},
    observability::WebRtcSignalingObs,
    whip::{bounded_body, build_sdp_created_response, read_offer},
};

pub(crate) async fn serve(
    State(ctx): State<HttpServerContext>,
    Whep(authorization): Whep,
    req: Request,
) -> HttpServerResult<Response> {
    let offer_sdp = read_offer(req).await?;
    let stream_key = authorization.payload().stream.to_string();
    let req = WhepPlayRequest {
        authorization,
        offer_sdp,
    };
    let response = ctx
        .service_bus
        .request(req)
        .await
        .map_err(|_| {
            WebRtcSignalingObs::on_service_unavailable("whep");
            StatusCode::SERVICE_UNAVAILABLE
        })?
        .map_err(|err| {
            let status = signaling_status(err);
            WebRtcSignalingObs::on_offer_rejected("whep", &stream_key, status);
            status
        })?;
    WebRtcSignalingObs::on_offer_accepted("whep", &stream_key, &response.session_id);
    let mut http = build_sdp_created_response(
        &response.session_id,
        &response.etag,
        response.sdp,
        &ctx.ice_servers,
    );
    if response.has_simulcast
        && let Ok(val) = HeaderValue::from_str(&format!(
            "</webrtc/v1/resource/{}/layer>; rel=\"urn:ietf:params:whep:ext:core:layer\"",
            response.session_id
        ))
    {
        http.headers_mut().append(header::LINK, val);
    }
    Ok(http)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SelectLayerBody {
    layer: String,
}

pub(crate) async fn select_layer(
    State(ctx): State<HttpServerContext>,
    Resource(authorization): Resource,
    req: Request,
) -> HttpServerResult<Json<WebRtcSelectLayerResponse>> {
    if !single_header(req.headers(), header::CONTENT_TYPE)?
        .is_some_and(|ct| mime_matches(ct, "application/json"))
    {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE.into());
    }
    let body = bounded_body(req.into_body(), 4096).await?;
    let parsed: SelectLayerBody =
        serde_json::from_slice(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    let id = LayerId::new(parsed.layer).map_err(|_| StatusCode::BAD_REQUEST)?;
    dispatch_layer_selection(ctx, authorization, LayerSelection::Fixed(id)).await
}

pub(crate) async fn reset_layer(
    State(ctx): State<HttpServerContext>,
    Resource(authorization): Resource,
) -> HttpServerResult<Json<WebRtcSelectLayerResponse>> {
    dispatch_layer_selection(ctx, authorization, LayerSelection::Auto).await
}

async fn dispatch_layer_selection(
    ctx: HttpServerContext,
    authorization: AuthorizedRequest<ResourceIntent>,
    layer: LayerSelection,
) -> HttpServerResult<Json<WebRtcSelectLayerResponse>> {
    let req = WebRtcSelectLayerRequest {
        authorization,
        layer,
    };
    let response = ctx
        .service_bus
        .request(req)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .map_err(signaling_status)?;
    Ok(Json(response))
}
