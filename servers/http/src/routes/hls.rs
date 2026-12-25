//! HTTP Live Streaming (HLS / LL-HLS over CMAF) route handlers.

use axum::{
    Extension,
    extract::State,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};

use codec_common::audio::AudioConfig;
use hls_formats::{
    playlist::MasterPlaylist,
    types::{MediaRendition, MediaType, Resolution, VariantStream},
};

use crate::{
    errors::HttpServerResult,
    server::{HttpServerContext, delivery::WindowRequest},
};

use super::manifest::{
    ManifestScope, SEGMENT_HEADERS, bind_window, collect_layers, instance_base, select_publication,
};
use super::media::{Hls, HlsAsset, format_playback_query_suffix};

const MIME_M3U8: &str = "application/vnd.apple.mpegurl";
const PLAYLIST_HEADERS: [(axum::http::HeaderName, &str); 2] = [
    (header::CONTENT_TYPE, MIME_M3U8),
    (header::CACHE_CONTROL, "private, no-cache, no-store"),
];

pub(crate) async fn serve(
    State(ctx): State<HttpServerContext>,
    delivery: Option<Extension<WindowRequest>>,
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
                let channels = match init.audio_config.as_deref() {
                    Some(AudioConfig::Ac3(cfg)) => Some(cfg.channels()),
                    _ => None,
                };
                Ok((
                    variant,
                    channels,
                    handle.master_guarantees_independent_segments(),
                ))
            })
            .await?;
            let mut master = MasterPlaylist {
                version: Some(7),
                independent_segments: layers.iter().all(|(_, _, independent)| *independent),
                media: Vec::new(),
                variants: Vec::with_capacity(layers.len()),
            };
            for (mut variant, channels, _) in layers {
                if let Some(count) = channels {
                    let group_id = format!("ac3-{count}");
                    if !master.media.iter().any(|r| r.group_id == group_id) {
                        master.media.push(MediaRendition {
                            media_type: MediaType::Audio,
                            group_id: group_id.clone(),
                            name: "Main".to_owned(),
                            language: None,
                            default: true,
                            autoselect: true,
                            channels: Some(count.to_string()),
                            // RFC 8216 §4.3.4.2.1: audio is in the variant itself.
                            uri: None,
                        });
                    }
                    variant.audio = Some(group_id);
                }
                master.variants.push(variant);
            }
            let body = master.to_m3u8();
            Ok((PLAYLIST_HEADERS, body).into_response())
        }
        HlsAsset::MediaPlaylist => {
            let window = match hls.instance_id.as_deref() {
                Some(instance_id) => ctx
                    .cmaf_packager
                    .resolve_by_instance(&request, instance_id)?,
                None => {
                    let (selection, _) =
                        select_publication(&ctx, &request, ManifestScope::SingleWindow).await?;
                    ctx.cmaf_packager
                        .get_or_start_for_publication(
                            &request,
                            Some(&selection),
                            &ctx.stream_center,
                            &ctx.playback,
                            &ctx.observability,
                        )
                        .await?
                }
            };
            let handle = bind_window(window, delivery);
            handle
                .wait_for_playlist(hls.query.msn, hls.query.part, request.grant())
                .await?;
            let asset_prefix = if hls.instance_id.is_none() {
                format!("instances/{}/", handle.instance_id())
            } else {
                String::new()
            };
            let query_layer = (!hls.has_path_layer)
                .then(|| intent.options.preferred_layer())
                .flatten();
            let query_suffix = format_playback_query_suffix(intent.options.tracks(), query_layer);
            let playlist = handle
                .render_hls_media_playlist(&asset_prefix, &query_suffix)
                .to_m3u8();
            Ok((PLAYLIST_HEADERS, playlist).into_response())
        }
        asset => {
            let instance_id = hls.instance_id.as_deref().ok_or(StatusCode::NOT_FOUND)?;
            let window = ctx
                .cmaf_packager
                .resolve_by_instance(&request, instance_id)?;
            let handle = bind_window(window, delivery);
            let grant = request.grant();
            let bytes = match asset {
                HlsAsset::InitSegment => handle.get_init(grant).await?.bytes,
                HlsAsset::MediaSegment(msn) => {
                    handle.wait_ready(grant).await?;
                    handle.get_segment(msn, grant)?
                }
                HlsAsset::PartialSegment(msn, part) => {
                    handle.get_part_blocking(msn, part, grant).await?
                }
                HlsAsset::MasterPlaylist | HlsAsset::MediaPlaylist => unreachable!(),
            };
            Ok((SEGMENT_HEADERS, bytes).into_response())
        }
    }
}
