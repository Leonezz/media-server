use axum::{
    Json,
    extract::{Request, State},
    http::{HeaderValue, StatusCode, header},
    response::Response,
};
use iana_formats::media_types::mime_matches;
use server_utils::auth::{AuthorizedRequest, ResourceIntent};
use stream_types::{LayerId, LayerSelection};
use webrtc_signaling::{WebRtcSelectLayerRequest, WebRtcSelectLayerResponse, WhepPlayRequest};

use yams_diagnostics::{ResultExt, frame, reason};

use crate::{
    errors::{HttpServerError, HttpServerResult, signaling_status},
    server::HttpServerContext,
};

use super::{
    media::{Resource, Whep, single_header},
    observability::WebRtcSignalingObs,
    whip::{bounded_body, build_sdp_created_response, read_offer},
};

#[tracing::instrument(target = "yams.span", name = "whep.offer", skip_all)]
pub(crate) async fn serve(
    State(ctx): State<HttpServerContext>,
    Whep(mut authorization): Whep,
    req: Request,
) -> HttpServerResult<Response> {
    let offer_sdp = read_offer(req).await?;
    let stream_key = authorization.payload().stream.to_string();
    let disclosure = if ctx.client_ice_servers.is_empty() {
        None
    } else {
        ctx.auth.ice_disclosure(&authorization).ok()
    };
    let proof = ctx.auth.bind_whep_resource(&mut authorization);
    let req = WhepPlayRequest {
        authorization,
        offer_sdp,
    };
    let mut handoff = ctx
        .signaling
        .as_ref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?
        .play(req)
        .await
        .map_err(|err| {
            if matches!(err, webrtc_signaling::WebRtcSignalingError::Unavailable) {
                WebRtcSignalingObs::on_service_unavailable(&ctx.observability, "whep");
            }
            let status = signaling_status(&err);
            WebRtcSignalingObs::on_offer_rejected(&ctx.observability, "whep", &stream_key, status);
            err
        })?;
    let (response, lease) = handoff.take_reply()?;
    let mut http = build_sdp_created_response(
        &response.session_id,
        &response.etag,
        lease.body(response.sdp),
        if disclosure.is_some_and(|grant| !grant.is_expired()) {
            &ctx.client_ice_servers
        } else {
            &[]
        },
    )?;
    if let Some(proof) = proof {
        let mut value =
            HeaderValue::from_str(&proof).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        value.set_sensitive(true);
        http.headers_mut().insert("whep-resource-token", value);
    }
    if response.has_simulcast
        && let Ok(val) = HeaderValue::from_str(&format!(
            "</webrtc/v1/resource/{}/layer>; rel=\"urn:ietf:params:whep:ext:core:layer\"",
            response.session_id
        ))
    {
        http.headers_mut().append(header::LINK, val);
    }
    handoff.claim()?;
    WebRtcSignalingObs::on_offer_accepted(
        &ctx.observability,
        "whep",
        &stream_key,
        &response.session_id,
    );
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
        serde_json::from_slice(&body).ctx(HttpServerError::SignalingBody, |e| {
            frame!(
                "whep.layer",
                bytes = body.len(),
                line = e.line(),
                column = e.column()
            )
            .with_reason(reason!("webrtc.layer_json"))
        })?;
    let id = LayerId::new(parsed.layer).ctx(HttpServerError::SignalingBody, |_| {
        frame!("whep.layer").with_reason(reason!("webrtc.invalid_layer"))
    })?;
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
        .signaling
        .as_ref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?
        .select_layer(req)
        .await?;
    Ok(Json(response))
}
