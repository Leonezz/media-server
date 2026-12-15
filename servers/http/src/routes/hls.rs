//! HTTP Live Streaming (HLS / LL-HLS over CMAF) route handlers.

use axum::{
    extract::State,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};

use hls_formats::{
    playlist::MasterPlaylist,
    types::{Resolution, VariantStream},
};

use crate::{
    errors::HttpServerResult, server::HttpServerContext,
    sessions::cmaf_packager::obs::CmafPackagerObs,
};

use super::manifest::{collect_layers, instance_base};
use super::media::{Hls, HlsAsset, format_playback_query_suffix};

const MIME_M3U8: &str = "application/vnd.apple.mpegurl";
const MIME_MP4: &str = "video/mp4";

pub(crate) async fn serve(
    State(ctx): State<HttpServerContext>,
    hls: Hls,
) -> HttpServerResult<Response> {
    let request = hls.request;
    let intent = request.payload();

    match hls.asset {
        HlsAsset::MasterPlaylist => {
            let query_suffix = &format_playback_query_suffix(intent.options.tracks(), None);
            let layers = collect_layers(&ctx, request, |handle, authorized| async move {
                let layer = authorized.payload().options.preferred_layer();
                let init = handle.get_init(authorized.grant()).await?;
                let base = instance_base(layer, handle.instance_id());
                let variant = VariantStream {
                    bandwidth: handle.estimated_bandwidth_bps(),
                    average_bandwidth: None,
                    codecs: init.codecs_attr(),
                    resolution: init
                        .video_dimensions
                        .map(|(width, height)| Resolution { width, height }),
                    frame_rate: None,
                    audio: None,
                    uri: format!("{base}index.m3u8{query_suffix}"),
                };
                Ok((variant, handle.master_guarantees_independent_segments()))
            })
            .await?;
            let master = MasterPlaylist {
                version: Some(7),
                independent_segments: layers.iter().all(|(_, independent)| *independent),
                media: Vec::new(),
                variants: layers.into_iter().map(|(variant, _)| variant).collect(),
            };
            let body = master.to_m3u8();
            CmafPackagerObs::record_egress_bytes(&ctx.observability, "hls", body.len() as u64);
            Ok((
                [
                    (header::CONTENT_TYPE, MIME_M3U8),
                    (header::CACHE_CONTROL, "private, no-cache, no-store"),
                ],
                body,
            )
                .into_response())
        }
        HlsAsset::MediaPlaylist => {
            let (handle, asset_prefix) = match hls.instance_id.as_deref() {
                Some(instance_id) => {
                    let h = ctx.cmaf_packager.get_by_instance(&request, instance_id)?;
                    (h, String::new())
                }
                None => {
                    let h = ctx
                        .cmaf_packager
                        .get_or_start(&request, &ctx.stream_center, &ctx.observability)
                        .await?;
                    let prefix = format!("instances/{}/", h.instance_id());
                    (h, prefix)
                }
            };
            handle
                .wait_for_playlist(hls.query.msn, hls.query.part, request.grant())
                .await?;
            let query_layer = (!hls.has_path_layer)
                .then(|| intent.options.preferred_layer())
                .flatten();
            let query_suffix = format_playback_query_suffix(intent.options.tracks(), query_layer);
            let playlist = handle.render_hls_media_playlist(&asset_prefix, &query_suffix);
            let body = playlist.to_m3u8();
            CmafPackagerObs::record_egress_bytes(&ctx.observability, "hls", body.len() as u64);
            Ok((
                [
                    (header::CONTENT_TYPE, MIME_M3U8),
                    (header::CACHE_CONTROL, "private, no-cache, no-store"),
                ],
                body,
            )
                .into_response())
        }
        HlsAsset::InitSegment => {
            let Some(instance_id) = hls.instance_id.as_deref() else {
                return Err(StatusCode::NOT_FOUND.into());
            };
            let handle = ctx.cmaf_packager.get_by_instance(&request, instance_id)?;
            let init = handle.get_init(request.grant()).await?;
            CmafPackagerObs::record_egress_bytes(
                &ctx.observability,
                "hls",
                init.bytes.len() as u64,
            );
            Ok((
                [
                    (header::CONTENT_TYPE, MIME_MP4),
                    (header::CACHE_CONTROL, "private, no-store"),
                ],
                init.bytes,
            )
                .into_response())
        }
        HlsAsset::MediaSegment(msn) => {
            let Some(instance_id) = hls.instance_id.as_deref() else {
                return Err(StatusCode::NOT_FOUND.into());
            };
            let handle = ctx.cmaf_packager.get_by_instance(&request, instance_id)?;
            handle.wait_ready(request.grant()).await?;
            let bytes = handle.get_segment(msn, request.grant())?;
            CmafPackagerObs::record_egress_bytes(&ctx.observability, "hls", bytes.len() as u64);
            Ok((
                [
                    (header::CONTENT_TYPE, MIME_MP4),
                    (header::CACHE_CONTROL, "private, no-store"),
                ],
                bytes,
            )
                .into_response())
        }
        HlsAsset::PartialSegment(msn, part) => {
            let Some(instance_id) = hls.instance_id.as_deref() else {
                return Err(StatusCode::NOT_FOUND.into());
            };
            let handle = ctx.cmaf_packager.get_by_instance(&request, instance_id)?;
            let bytes = handle.get_part_blocking(msn, part, request.grant()).await?;
            CmafPackagerObs::record_egress_bytes(&ctx.observability, "hls", bytes.len() as u64);
            Ok((
                [
                    (header::CONTENT_TYPE, MIME_MP4),
                    (header::CACHE_CONTROL, "private, no-store"),
                ],
                bytes,
            )
                .into_response())
        }
    }
}
