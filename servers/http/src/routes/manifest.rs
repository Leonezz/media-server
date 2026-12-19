//! Resolve one authorized publication across all HLS variants or DASH representations.

use std::sync::Arc;

use axum::{
    Extension,
    http::{StatusCode, header},
};

use server_utils::auth::{AuthError, AuthorizedRequest, PlayIntent};
use stream_center::{errors::StreamCenterError, events::PublicationKey};
use stream_types::{LayerId, LayerSelection};

use crate::{
    errors::{HttpServerError, HttpServerResult},
    server::{HttpServerContext, delivery::WindowRequest},
    sessions::cmaf_packager::{CmafPackagerHandle, CmafPackagerResult, ResolvedWindow},
};

use super::media::encode_path_segment;

async fn select_publication(
    ctx: &HttpServerContext,
    intent: &PlayIntent,
) -> CmafPackagerResult<(PublicationKey, Vec<String>)> {
    let layer = intent.options.preferred_layer();
    let tracks = intent.options.tracks();
    match ctx
        .stream_center
        .describe_layer(&intent.stream, layer)
        .await
    {
        Ok(desc) => {
            let publication = desc.key();
            let layers = if layer.is_none() && tracks.video() {
                desc.track_ids.simulcast_rids
            } else {
                Vec::new()
            };
            Ok((publication, layers))
        }
        Err(err @ StreamCenterError::StreamNotFound(_)) => ctx
            .cmaf_packager
            .resolve_retained_manifest_layers(&intent.stream, tracks, layer)
            .ok_or_else(|| err.into()),
        Err(err) => Err(err.into()),
    }
}

/// Keep protocol-specific readiness and snapshot decisions with the caller.
/// A successful subset wins, then an authorized failure, then a denial
/// if no layer could be authorized.
pub(super) async fn collect_layers<T, F>(
    ctx: &HttpServerContext,
    request: AuthorizedRequest<PlayIntent>,
    prepare: impl Fn(Arc<CmafPackagerHandle>, AuthorizedRequest<PlayIntent>) -> F,
) -> HttpServerResult<Vec<T>>
where
    F: Future<Output = CmafPackagerResult<T>> + Send,
{
    let (publication, layers) = select_publication(ctx, request.payload()).await?;
    let load = |authorized: AuthorizedRequest<PlayIntent>| {
        let publication = &publication;
        let prepare = &prepare;
        async move {
            let handle = ctx
                .cmaf_packager
                .get_or_start_for_publication(
                    &authorized,
                    Some(publication),
                    &ctx.stream_center,
                    &ctx.observability,
                )
                .await?
                .handle;
            prepare(handle, authorized).await
        }
    };

    if layers.is_empty() {
        return Ok(vec![load(request).await?]);
    }

    let mut prepared = Vec::new();
    let mut denied = false;
    let mut failure = None;
    for rid in layers {
        let Ok(layer) = LayerId::new(rid) else {
            continue;
        };
        let authorized = match request.authorize_sub_play(LayerSelection::Fixed(layer)) {
            Ok(sub) => sub,
            Err(AuthError::Forbidden { .. }) => {
                denied = true;
                continue;
            }
            Err(err) => return Err(err.into()),
        };
        match load(authorized).await.map_err(HttpServerError::from) {
            Ok(item) => prepared.push(item),
            // A missing layer must not hide a more specific failure from another layer.
            Err(error) if error.status() == StatusCode::NOT_FOUND && failure.is_some() => {}
            Err(err) => failure = Some(err),
        }
    }
    if !prepared.is_empty() {
        Ok(prepared)
    } else if let Some(err) = failure {
        Err(err)
    } else if denied {
        Err(StatusCode::FORBIDDEN.into())
    } else {
        Err(StatusCode::NOT_FOUND.into())
    }
}

pub(super) fn instance_base(layer: Option<&str>, instance: &str) -> String {
    match layer {
        Some(rid) => format!("layers/{}/instances/{instance}/", encode_path_segment(rid)),
        None => format!("instances/{instance}/"),
    }
}

pub(super) const SEGMENT_HEADERS: [(axum::http::HeaderName, &str); 2] = [
    (header::CONTENT_TYPE, "video/mp4"),
    (header::CACHE_CONTROL, "private, no-store"),
];

/// Only exact assets own a single window, including any wait before headers.
pub(super) fn bind_window(
    window: ResolvedWindow,
    request: Option<Extension<WindowRequest>>,
) -> Arc<CmafPackagerHandle> {
    if let Some(Extension(request)) = request {
        request.bind(
            &window.handle.delivery,
            window.handle.instance_id(),
            window.archive,
        );
    }
    window.handle
}
