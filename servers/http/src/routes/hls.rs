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
use stream_center::{errors::StreamCenterError, stream_source::PlayProtocol};
use stream_types::{LayerId, LayerSelection, PlaybackOptions};

use crate::{
    errors::HttpServerResult,
    server::HttpServerContext,
    sessions::cmaf_packager::{errors::CmafPackagerError, obs::CmafPackagerObs},
};

use super::media::{Hls, HlsAsset, encode_path_segment, format_playback_query_suffix};

const MIME_M3U8: &str = "application/vnd.apple.mpegurl";
const MIME_MP4: &str = "video/mp4";

fn record_simulcast_err(slot: &mut Option<CmafPackagerError>, err: CmafPackagerError) {
    let is_not_found = matches!(
        err,
        CmafPackagerError::NotFound
            | CmafPackagerError::StreamCenterError(
                StreamCenterError::StreamNotFound(_) | StreamCenterError::InvalidLayer(_)
            )
    );
    if slot.is_none() || !is_not_found {
        *slot = Some(err);
    }
}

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
            let desc = match ctx
                .stream_center
                .describe_layer(&intent.stream, intent.options.preferred_layer())
                .await
            {
                Ok(desc) => Some(desc),
                Err(StreamCenterError::StreamNotFound(_)) => None,
                Err(err) => return Err(CmafPackagerError::from(err).into()),
            };

            let simulcast_rids: Vec<String> =
                if intent.options.preferred_layer().is_none() && intent.options.tracks().video() {
                    if let Some(ref d) = desc {
                        d.track_ids.simulcast_rids.clone()
                    } else {
                        let cached = ctx
                            .cmaf_packager
                            .active_layers_for_stream(&intent.stream, intent.options.tracks());
                        if !cached.is_empty() && cached.iter().all(Option::is_some) {
                            cached.into_iter().flatten().collect()
                        } else {
                            Vec::new()
                        }
                    }
                } else {
                    Vec::new()
                };

            let query_suffix = format_playback_query_suffix(intent.options.tracks(), None);
            let mut variants = Vec::new();
            let mut any_auth_denied = false;
            let mut last_permitted_err: Option<CmafPackagerError> = None;

            if simulcast_rids.is_empty() {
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
                        Some(layer) => {
                            format!(
                                "layers/{}/index.m3u8{query_suffix}",
                                encode_path_segment(layer)
                            )
                        }
                        None => format!("index.m3u8{query_suffix}"),
                    },
                });
            } else {
                for rid in &simulcast_rids {
                    let Ok(layer_id) = LayerId::new(rid.clone()) else {
                        continue;
                    };
                    let sub_grant =
                        match request.authorize_sub_play(LayerSelection::Fixed(layer_id.clone())) {
                            Ok(g) => g,
                            Err(AuthError::Forbidden { .. }) => {
                                any_auth_denied = true;
                                continue;
                            }
                            Err(err) => return Err(err.into()),
                        };
                    let Ok(layer_opts) = PlaybackOptions::new(
                        intent.options.tracks(),
                        intent.options.replay(),
                        LayerSelection::Fixed(layer_id),
                    ) else {
                        continue;
                    };
                    let handle = match ctx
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
                    {
                        Ok(h) => h,
                        Err(err) => {
                            record_simulcast_err(&mut last_permitted_err, err);
                            continue;
                        }
                    };
                    match handle.get_init(&sub_grant).await {
                        Ok(init) => {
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
                                uri: format!(
                                    "layers/{}/index.m3u8{query_suffix}",
                                    encode_path_segment(rid)
                                ),
                            });
                        }
                        Err(err) => {
                            record_simulcast_err(&mut last_permitted_err, err);
                        }
                    }
                }
            }

            if variants.is_empty() {
                if let Some(err) = last_permitted_err {
                    return Err(err.into());
                }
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
                    (header::CACHE_CONTROL, "private, no-cache, no-store"),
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
            let query_layer = (!hls.has_path_layer)
                .then(|| intent.options.preferred_layer())
                .flatten();
            let query_suffix = format_playback_query_suffix(intent.options.tracks(), query_layer);
            let playlist = handle.render_hls_media_playlist(&query_suffix);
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
                    (header::CACHE_CONTROL, "private, no-store"),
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
                    (header::CACHE_CONTROL, "private, no-store"),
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
                    (header::CACHE_CONTROL, "private, no-store"),
                ],
                bytes,
            )
                .into_response())
        }
    }
}
