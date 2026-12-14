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
use server_utils::auth::AuthError;
use stream_center::stream_source::PlayProtocol;
use stream_types::LayerId;

use crate::{
    errors::HttpServerResult,
    server::HttpServerContext,
    sessions::cmaf_packager::{errors::CmafPackagerError, obs::CmafPackagerObs},
};

use super::media::{Hls, HlsAsset};

const MIME_M3U8: &str = "application/vnd.apple.mpegurl";
const MIME_MP4: &str = "video/mp4";

pub(crate) async fn serve(
    State(ctx): State<HttpServerContext>,
    hls: Hls,
) -> HttpServerResult<Response> {
    let request = hls.request;
    let meta = request.meta().clone();
    let grant = request.grant().clone();
    let intent = request.payload().clone();

    match hls.asset {
        HlsAsset::MasterPlaylist => {
            let desc = ctx
                .stream_center
                .describe_layer(&intent.stream, intent.options.preferred_layer())
                .await
                .map_err(CmafPackagerError::from)?;

            let mut variants = Vec::new();
            let mut any_auth_denied = false;
            if desc.track_ids.simulcast_rids.is_empty()
                || intent.options.preferred_layer().is_some()
            {
                let handle = ctx
                    .cmaf_packager
                    .get_or_start(
                        PlayProtocol::HLS,
                        &intent.stream,
                        &intent.options,
                        &meta,
                        &grant,
                        &ctx.stream_center,
                        &ctx.observability,
                    )
                    .await?;
                let init = handle.get_init(&grant).await?;
                variants.push(VariantStream {
                    bandwidth: handle.estimated_bandwidth_bps(),
                    average_bandwidth: None,
                    codecs: init.codecs_attr(),
                    resolution: init.video_dimensions.map(|(w, h)| Resolution {
                        width: w,
                        height: h,
                    }),
                    frame_rate: None,
                    audio: None,
                    uri: match intent.options.preferred_layer() {
                        Some(layer) => format!("layers/{layer}/index.m3u8"),
                        None => "index.m3u8".to_owned(),
                    },
                });
            } else {
                for rid in &desc.track_ids.simulcast_rids {
                    let Ok(layer_id) = LayerId::new(rid.clone()) else {
                        continue;
                    };
                    let sub_grant = match request
                        .authorize_sub_play(stream_types::LayerSelection::Fixed(layer_id.clone()))
                    {
                        Ok(g) => g,
                        Err(AuthError::Forbidden { .. }) => {
                            any_auth_denied = true;
                            continue;
                        }
                        Err(err) => return Err(err.into()),
                    };
                    let Ok(layer_opts) = stream_types::PlaybackOptions::new(
                        intent.options.tracks(),
                        intent.options.replay(),
                        stream_types::LayerSelection::Fixed(layer_id),
                    ) else {
                        continue;
                    };
                    if let Ok(handle) = ctx
                        .cmaf_packager
                        .get_or_start(
                            PlayProtocol::HLS,
                            &intent.stream,
                            &layer_opts,
                            &meta,
                            &sub_grant,
                            &ctx.stream_center,
                            &ctx.observability,
                        )
                        .await
                        && let Ok(init) = handle.get_init(&sub_grant).await
                    {
                        variants.push(VariantStream {
                            bandwidth: handle.estimated_bandwidth_bps(),
                            average_bandwidth: None,
                            codecs: init.codecs_attr(),
                            resolution: init.video_dimensions.map(|(w, h)| Resolution {
                                width: w,
                                height: h,
                            }),
                            frame_rate: None,
                            audio: None,
                            uri: format!("layers/{rid}/index.m3u8"),
                        });
                    }
                }
            }

            if variants.is_empty() {
                if any_auth_denied {
                    return Err(StatusCode::FORBIDDEN.into());
                }
                return Err(StatusCode::NOT_FOUND.into());
            }

            let master = MasterPlaylist {
                version: Some(7),
                independent_segments: true,
                media: Vec::new(),
                variants,
            };
            let body = master.to_m3u8();
            CmafPackagerObs::record_egress_bytes(&ctx.observability, "hls", body.len() as u64);
            Ok((
                [
                    (header::CONTENT_TYPE, MIME_M3U8),
                    (header::CACHE_CONTROL, "no-cache"),
                ],
                body,
            )
                .into_response())
        }
        HlsAsset::MediaPlaylist => {
            let handle = ctx
                .cmaf_packager
                .get_or_start(
                    PlayProtocol::HLS,
                    &intent.stream,
                    &intent.options,
                    &meta,
                    &grant,
                    &ctx.stream_center,
                    &ctx.observability,
                )
                .await?;
            handle
                .wait_for_playlist(hls.query.msn, hls.query.part, &grant)
                .await?;
            let playlist = handle.render_hls_media_playlist();
            let body = playlist.to_m3u8();
            CmafPackagerObs::record_egress_bytes(&ctx.observability, "hls", body.len() as u64);
            Ok((
                [
                    (header::CONTENT_TYPE, MIME_M3U8),
                    (header::CACHE_CONTROL, "no-cache"),
                ],
                body,
            )
                .into_response())
        }
        HlsAsset::InitSegment => {
            let handle = ctx
                .cmaf_packager
                .get_or_start(
                    PlayProtocol::HLS,
                    &intent.stream,
                    &intent.options,
                    &meta,
                    &grant,
                    &ctx.stream_center,
                    &ctx.observability,
                )
                .await?;
            let init = handle.get_init(&grant).await?;
            CmafPackagerObs::record_egress_bytes(
                &ctx.observability,
                "hls",
                init.bytes.len() as u64,
            );
            Ok((
                [
                    (header::CONTENT_TYPE, MIME_MP4),
                    (header::CACHE_CONTROL, "public, max-age=3600"),
                ],
                init.bytes,
            )
                .into_response())
        }
        HlsAsset::MediaSegment(msn) => {
            let handle = ctx
                .cmaf_packager
                .get_or_start(
                    PlayProtocol::HLS,
                    &intent.stream,
                    &intent.options,
                    &meta,
                    &grant,
                    &ctx.stream_center,
                    &ctx.observability,
                )
                .await?;
            handle.wait_ready(&grant).await?;
            let bytes = handle.get_segment(msn, &grant)?;
            CmafPackagerObs::record_egress_bytes(&ctx.observability, "hls", bytes.len() as u64);
            Ok((
                [
                    (header::CONTENT_TYPE, MIME_MP4),
                    (header::CACHE_CONTROL, "public, max-age=60"),
                ],
                bytes,
            )
                .into_response())
        }
        HlsAsset::PartialSegment(msn, part) => {
            let handle = ctx
                .cmaf_packager
                .get_or_start(
                    PlayProtocol::HLS,
                    &intent.stream,
                    &intent.options,
                    &meta,
                    &grant,
                    &ctx.stream_center,
                    &ctx.observability,
                )
                .await?;
            let bytes = handle.get_part_blocking(msn, part, &grant).await?;
            CmafPackagerObs::record_egress_bytes(&ctx.observability, "hls", bytes.len() as u64);
            Ok((
                [
                    (header::CONTENT_TYPE, MIME_MP4),
                    (header::CACHE_CONTROL, "public, max-age=60"),
                ],
                bytes,
            )
                .into_response())
        }
    }
}
