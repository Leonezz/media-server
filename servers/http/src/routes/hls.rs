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
use stream_center::errors::StreamCenterError;
use stream_types::{LayerId, LayerSelection};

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
    let intent = request.payload().clone();

    match hls.asset {
        HlsAsset::MasterPlaylist => {
            let (target_pub, simulcast_rids) = match ctx
                .stream_center
                .describe_layer(&intent.stream, intent.options.preferred_layer())
                .await
            {
                Ok(desc) => {
                    let rids = if intent.options.preferred_layer().is_none()
                        && intent.options.tracks().video()
                    {
                        desc.track_ids.simulcast_rids.clone()
                    } else {
                        Vec::new()
                    };
                    (desc.key(), rids)
                }
                Err(err @ StreamCenterError::StreamNotFound(_)) => {
                    let Some((retained_pub, cached)) =
                        ctx.cmaf_packager.latest_retained_publication(
                            &intent.stream,
                            intent.options.tracks(),
                            intent.options.preferred_layer(),
                        )
                    else {
                        return Err(CmafPackagerError::from(err).into());
                    };
                    let rids = if intent.options.preferred_layer().is_none()
                        && intent.options.tracks().video()
                        && !cached.is_empty()
                        && cached.iter().all(Option::is_some)
                    {
                        cached.into_iter().flatten().collect()
                    } else {
                        Vec::new()
                    };
                    (retained_pub, rids)
                }
                Err(err) => return Err(CmafPackagerError::from(err).into()),
            };

            let query_suffix = format_playback_query_suffix(intent.options.tracks(), None);
            let mut variants = Vec::new();
            let mut all_independent = true;
            let mut any_auth_denied = false;
            let mut last_permitted_err: Option<CmafPackagerError> = None;

            if simulcast_rids.is_empty() {
                let handle = ctx
                    .cmaf_packager
                    .get_or_start_for_publication(
                        &request,
                        Some(&target_pub),
                        &ctx.stream_center,
                        &ctx.observability,
                    )
                    .await?;
                let init = handle.get_init(request.grant()).await?;
                all_independent &= handle.master_guarantees_independent_segments();
                let instance_id = handle.instance_id();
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
                        Some(layer) => format!(
                            "layers/{}/instances/{instance_id}/index.m3u8{query_suffix}",
                            encode_path_segment(layer)
                        ),
                        None => format!("instances/{instance_id}/index.m3u8{query_suffix}"),
                    },
                });
            } else {
                for rid in &simulcast_rids {
                    let Ok(layer_id) = LayerId::new(rid.clone()) else {
                        continue;
                    };
                    let sub_request =
                        match request.authorize_sub_play(LayerSelection::Fixed(layer_id)) {
                            Ok(sub) => sub,
                            Err(AuthError::Forbidden { .. }) => {
                                any_auth_denied = true;
                                continue;
                            }
                            Err(err) => return Err(err.into()),
                        };
                    let handle = match ctx
                        .cmaf_packager
                        .get_or_start_for_publication(
                            &sub_request,
                            Some(&target_pub),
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
                    match handle.get_init(sub_request.grant()).await {
                        Ok(init) => {
                            all_independent &= handle.master_guarantees_independent_segments();
                            let instance_id = handle.instance_id();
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
                                    "layers/{}/instances/{instance_id}/index.m3u8{query_suffix}",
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
                independent_segments: all_independent,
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
