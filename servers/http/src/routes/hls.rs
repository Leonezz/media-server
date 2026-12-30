//! HTTP Live Streaming (CMAF, LL-HLS and MPEG-TS) route handlers.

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
use iana_formats::media_types::{APPLICATION_MP4, MediaTypeStatic, VIDEO_MP2T};

use crate::{
    errors::HttpServerResult,
    server::{HttpServerContext, delivery::WindowRequest},
    sessions::cmaf_packager::SegmentFormat,
};

use super::manifest::{
    ManifestScope, bind_window, collect_layers, instance_base, segment_headers, select_publication,
};
use super::media::{Hls, HlsAsset, format_playback_query_suffix};

const MIME_M3U8: &str = "application/vnd.apple.mpegurl";
const MIME_VTT: &str = "text/vtt; charset=utf-8";
const PLAYLIST_HEADERS: [(axum::http::HeaderName, &str); 2] = [
    (header::CONTENT_TYPE, MIME_M3U8),
    (header::CACHE_CONTROL, "private, no-cache, no-store"),
];
const VTT_HEADERS: [(axum::http::HeaderName, &str); 2] = [
    (header::CONTENT_TYPE, MIME_VTT),
    (header::CACHE_CONTROL, "private, no-cache, no-store"),
];

fn append_subtitle_codec(codecs: &mut Option<String>, subtitle: Option<&str>) {
    // A subtitle cannot complete an unavailable audio/video declaration.
    if let Some(codecs) = codecs
        && subtitle == Some("stpp")
        && !codecs.split(',').any(|c| c.trim() == "stpp")
    {
        codecs.push_str(",stpp");
    }
}

pub(crate) async fn serve(
    State(ctx): State<HttpServerContext>,
    delivery: Option<Extension<WindowRequest>>,
    hls: Hls,
) -> HttpServerResult<Response> {
    let request = hls.request;
    let intent = request.payload();
    let format = match hls.asset {
        HlsAsset::TsPlaylist | HlsAsset::TsSegment(_) => SegmentFormat::MpegTs,
        _ => SegmentFormat::Cmaf,
    };

    match hls.asset {
        HlsAsset::MasterPlaylist => {
            let query_suffix = &format_playback_query_suffix(intent.options.tracks(), None);
            let layers = collect_layers(&ctx, request, format, |handle, authorized| async move {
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
                    subtitles: None,
                    uri: format!("{base}index.m3u8{query_suffix}"),
                };
                let channels = match init.audio_config.as_deref() {
                    Some(AudioConfig::Ac3(cfg)) => Some(cfg.channels()),
                    _ => None,
                };
                let session_key = handle.hls_session_key();
                let subtitle_info = handle.has_subtitles().then(|| {
                    (
                        format!("{base}subs.m3u8{query_suffix}"),
                        handle.subtitle_language(),
                        handle.subtitle_codec(),
                    )
                });
                Ok((
                    variant,
                    channels,
                    session_key,
                    subtitle_info,
                    handle.master_guarantees_independent_segments(),
                ))
            })
            .await?;
            let mut master = MasterPlaylist {
                version: Some(7),
                independent_segments: layers.iter().all(|(_, _, _, _, independent)| *independent),
                session_keys: Vec::new(),
                media: Vec::new(),
                variants: Vec::with_capacity(layers.len()),
            };
            for (mut variant, channels, session_key, subtitle_info, _) in layers {
                if let Some(key) = session_key
                    && !master.session_keys.contains(&key)
                {
                    master.session_keys.push(key);
                }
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
                            forced: false,
                            characteristics: None,
                            channels: Some(count.to_string()),
                            // RFC 8216 §4.3.4.2.1: audio is in the variant itself.
                            uri: None,
                        });
                    }
                    variant.audio = Some(group_id);
                }
                if let Some((sub_uri, lang, sub_codec)) = subtitle_info {
                    append_subtitle_codec(&mut variant.codecs, sub_codec);
                    let group_id = "subs".to_owned();
                    if !master.media.iter().any(|r| r.group_id == group_id) {
                        master.media.push(MediaRendition {
                            media_type: MediaType::Subtitles,
                            group_id: group_id.clone(),
                            name: lang.clone().unwrap_or_else(|| "Subtitles".to_owned()),
                            language: lang,
                            default: true,
                            autoselect: true,
                            forced: false,
                            characteristics: None,
                            channels: None,
                            uri: Some(sub_uri),
                        });
                    }
                    variant.subtitles = Some(group_id);
                }
                master.variants.push(variant);
            }
            let body = master.to_m3u8();
            Ok((PLAYLIST_HEADERS, body).into_response())
        }
        HlsAsset::MediaPlaylist | HlsAsset::TsPlaylist | HlsAsset::SubtitlePlaylist => {
            let window = match hls.instance_id.as_deref() {
                Some(instance_id) => {
                    ctx.cmaf_packager
                        .resolve_by_instance(&request, instance_id, format)?
                }
                None => {
                    let (selection, _) =
                        select_publication(&ctx, &request, ManifestScope::SingleWindow(format))
                            .await?;
                    ctx.cmaf_packager
                        .get_or_start_for_publication(
                            &request,
                            format,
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
            let playlist = if hls.asset == HlsAsset::SubtitlePlaylist {
                handle
                    .render_hls_subtitle_playlist(&asset_prefix, &query_suffix)
                    .ok_or(StatusCode::NOT_FOUND)?
                    .to_m3u8()
            } else {
                handle
                    .render_hls_media_playlist(&asset_prefix, &query_suffix)?
                    .to_m3u8()
            };
            Ok((PLAYLIST_HEADERS, playlist).into_response())
        }
        asset => {
            let instance_id = hls.instance_id.as_deref().ok_or(StatusCode::NOT_FOUND)?;
            let window = if matches!(asset, HlsAsset::PartialSegment(..)) {
                ctx.cmaf_packager
                    .resolve_by_instance(&request, instance_id, format)?
            } else {
                ctx.cmaf_packager
                    .resolve_hls_asset(&request, instance_id, format)?
            };
            let handle = bind_window(window, delivery);
            let grant = request.grant();
            if matches!(
                asset,
                HlsAsset::SubtitleSegment(_)
                    | HlsAsset::SubtitleCmafSegment(_)
                    | HlsAsset::MediaSegment(_)
                    | HlsAsset::TsSegment(_)
            ) && !handle.is_closed_or_failed()
            {
                handle.wait_ready(grant).await?;
            }
            if let HlsAsset::SubtitleSegment(msn) = asset {
                let bytes = handle.get_subtitle_vtt(msn, grant)?;
                return Ok((VTT_HEADERS, bytes).into_response());
            }
            let bytes = match asset {
                HlsAsset::InitSegment => handle.get_hls_init(grant).await?,
                HlsAsset::SubtitleInitSegment => handle.get_subtitle_init(grant)?,
                HlsAsset::SubtitleCmafSegment(msn) => handle.get_subtitle_cmaf(msn, grant)?,
                HlsAsset::MediaSegment(msn) | HlsAsset::TsSegment(msn) => {
                    handle.get_segment(msn, grant)?
                }
                HlsAsset::PartialSegment(msn, part) => {
                    handle.get_part_blocking(msn, part, grant).await?
                }
                HlsAsset::MasterPlaylist
                | HlsAsset::MediaPlaylist
                | HlsAsset::TsPlaylist
                | HlsAsset::SubtitlePlaylist
                | HlsAsset::SubtitleSegment(_) => unreachable!(),
            };
            let mime = match asset {
                HlsAsset::SubtitleInitSegment | HlsAsset::SubtitleCmafSegment(_) => {
                    APPLICATION_MP4::MIME_TYPE
                }
                HlsAsset::TsSegment(_) => VIDEO_MP2T::MIME_TYPE,
                _ => handle.init_mime()?,
            };
            Ok((segment_headers(mime), bytes).into_response())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{MasterPlaylist, append_subtitle_codec};

    #[test]
    fn stpp_extends_only_complete_codec_lists() {
        let mut master = MasterPlaylist::parse(concat!(
            "#EXTM3U\n",
            "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"Main\",URI=\"subs.m3u8\"\n",
            "#EXT-X-STREAM-INF:BANDWIDTH=1000,SUBTITLES=\"subs\"\na.m3u8\n",
            "#EXT-X-STREAM-INF:BANDWIDTH=2000,CODECS=\"av01.0.08M.08,mp4a.40.2\",SUBTITLES=\"subs\"\nb.m3u8\n",
        )).unwrap();
        for variant in &mut master.variants {
            append_subtitle_codec(&mut variant.codecs, Some("stpp"));
            append_subtitle_codec(&mut variant.codecs, Some("stpp"));
        }
        let rendered = master.try_to_m3u8().unwrap();
        let mut variants = rendered
            .lines()
            .filter(|line| line.starts_with("#EXT-X-STREAM-INF:"));
        let incomplete = variants.next().unwrap();
        assert!(incomplete.contains("SUBTITLES=\"subs\"") && !incomplete.contains("CODECS="));
        assert!(
            variants
                .next()
                .unwrap()
                .contains("CODECS=\"av01.0.08M.08,mp4a.40.2,stpp\"")
        );
    }
}
