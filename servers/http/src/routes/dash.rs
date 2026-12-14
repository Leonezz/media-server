//! MPEG-DASH & Low-Latency DASH (LL-DASH over CMAF) HTTP route handlers.

use std::time::{SystemTime, UNIX_EPOCH};

use axum::{
    body::Body,
    extract::State,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, SecondsFormat};
use dash_formats::{
    mpd::Mpd,
    types::{
        AdaptationSet, ContentType, IsoDuration, Latency, MpdType, Period, Representation,
        SegmentTemplate, ServiceDescription, UtcTiming,
    },
};
use futures::StreamExt;
use server_utils::auth::AuthError;
use stream_center::{errors::StreamCenterError, stream_source::PlayProtocol};
use stream_types::{LayerId, LayerSelection, PlaybackOptions};

use crate::{
    errors::HttpServerResult,
    server::HttpServerContext,
    sessions::cmaf_packager::{
        errors::CmafPackagerError, manager::DashSegmentStream, obs::CmafPackagerObs,
    },
};

use super::media::{Dash, DashAsset};

const MIME_MPD: &str = "application/dash+xml";
const MIME_MP4: &str = "video/mp4";

pub(crate) async fn serve(
    State(ctx): State<HttpServerContext>,
    dash: Dash,
) -> HttpServerResult<Response> {
    let request = dash.request;
    let meta = request.meta().clone();
    let grant = request.grant().clone();
    let intent = request.payload().clone();

    match dash.asset {
        DashAsset::Manifest => {
            let desc = match ctx
                .stream_center
                .describe_layer(&intent.stream, intent.options.preferred_layer())
                .await
            {
                Ok(desc) => Some(desc),
                Err(StreamCenterError::StreamNotFound(_)) => None,
                Err(err) => return Err(CmafPackagerError::from(err).into()),
            };

            let mut snapshots = Vec::new();
            let mut any_auth_denied = false;
            if let Some(ref d) = desc
                && !d.track_ids.simulcast_rids.is_empty()
                && intent.options.preferred_layer().is_none()
            {
                for rid in &d.track_ids.simulcast_rids {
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
                    if let Ok(handle) = ctx
                        .cmaf_packager
                        .get_or_start(
                            PlayProtocol::DASH,
                            &intent.stream,
                            &layer_opts,
                            &meta,
                            &sub_grant,
                            &ctx.stream_center,
                            &ctx.observability,
                        )
                        .await
                        && handle.wait_ready(&sub_grant).await.is_ok()
                        && let Some(snap) = handle.dash_snapshot()
                    {
                        snapshots.push((rid.clone(), Some(format!("layers/{rid}/")), snap));
                    }
                }
            } else {
                let handle = ctx
                    .cmaf_packager
                    .get_or_start(
                        PlayProtocol::DASH,
                        &intent.stream,
                        &intent.options,
                        &meta,
                        &grant,
                        &ctx.stream_center,
                        &ctx.observability,
                    )
                    .await?;
                handle.wait_ready(&grant).await?;
                let snap = handle.dash_snapshot().ok_or(CmafPackagerError::NotFound)?;
                let rep_id = intent
                    .options
                    .preferred_layer()
                    .unwrap_or("main")
                    .to_owned();
                let base_url = intent
                    .options
                    .preferred_layer()
                    .map(|layer| format!("layers/{layer}/"));
                snapshots.push((rep_id, base_url, snap));
            }

            if snapshots.is_empty() {
                if any_auth_denied {
                    return Err(StatusCode::FORBIDDEN.into());
                }
                return Err(StatusCode::NOT_FOUND.into());
            }

            let mpd = build_mpd(snapshots);
            let body = mpd.to_xml();
            CmafPackagerObs::record_egress_bytes(&ctx.observability, "dash", body.len() as u64);
            Ok((
                [
                    (header::CONTENT_TYPE, MIME_MPD),
                    (header::CACHE_CONTROL, "no-cache"),
                ],
                body,
            )
                .into_response())
        }
        DashAsset::InitSegment => {
            let handle = ctx
                .cmaf_packager
                .get_or_start(
                    PlayProtocol::DASH,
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
                "dash",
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
        DashAsset::MediaSegment(msn) => {
            let handle = ctx
                .cmaf_packager
                .get_or_start(
                    PlayProtocol::DASH,
                    &intent.stream,
                    &intent.options,
                    &meta,
                    &grant,
                    &ctx.stream_center,
                    &ctx.observability,
                )
                .await?;
            match handle.open_dash_segment(msn, &grant).await? {
                DashSegmentStream::Complete(bytes) => {
                    CmafPackagerObs::record_egress_bytes(
                        &ctx.observability,
                        "dash",
                        bytes.len() as u64,
                    );
                    Ok((
                        [
                            (header::CONTENT_TYPE, MIME_MP4),
                            (header::CACHE_CONTROL, "public, max-age=60"),
                        ],
                        bytes,
                    )
                        .into_response())
                }
                DashSegmentStream::Chunked(chunk_stream) => {
                    let hub = ctx.observability.clone();
                    let body = Body::from_stream(chunk_stream.map(move |item| {
                        if let Ok(ref bytes) = item {
                            CmafPackagerObs::record_egress_bytes(&hub, "dash", bytes.len() as u64);
                        }
                        item
                    }));
                    Ok((
                        [
                            (header::CONTENT_TYPE, MIME_MP4),
                            (header::CACHE_CONTROL, "no-cache"),
                        ],
                        body,
                    )
                        .into_response())
                }
            }
        }
    }
}

fn build_mpd(
    entries: Vec<(
        String,
        Option<String>,
        crate::sessions::cmaf_packager::window::DashWindowSnapshot,
    )>,
) -> Mpd {
    let all_ended = entries.iter().all(|(_, _, s)| s.ended);
    let any_video = entries.iter().any(|(_, _, s)| s.init.has_video);
    let ast_ms = entries
        .iter()
        .map(|(_, _, s)| s.availability_start_unix_ms)
        .min()
        .unwrap_or_else(now_unix_ms);
    let now_ms = now_unix_ms();

    let target_seg_ms = entries
        .iter()
        .map(|(_, _, s)| s.target_seg_ms)
        .max()
        .unwrap_or(2000);
    let part_target_ms = entries
        .iter()
        .map(|(_, _, s)| s.part_target_ms)
        .min()
        .unwrap_or(250);
    let window_duration_ms = entries
        .iter()
        .map(|(_, _, s)| s.window_duration_ms)
        .max()
        .unwrap_or(target_seg_ms);
    let total_duration_ms = entries
        .iter()
        .map(|(_, _, s)| s.total_duration_ms)
        .max()
        .unwrap_or(target_seg_ms);

    let representations = entries
        .into_iter()
        .map(|(id, base_url, snap)| {
            let live = !snap.ended;
            let ato = live.then(|| {
                ((snap.target_seg_ms.saturating_sub(snap.part_target_ms)) as f64) / 1000.0
            });
            let mime = if snap.init.has_video {
                "video/mp4"
            } else {
                "audio/mp4"
            };
            Representation {
                id,
                bandwidth: snap.bandwidth_bps,
                codecs: snap.init.codecs_attr(),
                mime_type: Some(mime.to_owned()),
                width: snap.init.video_dimensions.map(|(w, _)| w),
                height: snap.init.video_dimensions.map(|(_, h)| h),
                frame_rate: None,
                audio_sampling_rate: None,
                base_url,
                segment_template: Some(SegmentTemplate {
                    timescale: 1000,
                    duration: None,
                    start_number: snap.start_number,
                    initialization: Some("init.mp4".to_owned()),
                    media: Some("seg_$Number$.m4s".to_owned()),
                    presentation_time_offset: None,
                    availability_time_offset: ato,
                    availability_time_complete: live.then_some(false),
                    timeline: snap.timeline,
                }),
            }
        })
        .collect();

    let adaptation_set = AdaptationSet {
        id: Some(0),
        content_type: Some(if any_video {
            ContentType::Video
        } else {
            ContentType::Audio
        }),
        mime_type: Some(if any_video { "video/mp4" } else { "audio/mp4" }.to_owned()),
        codecs: None,
        segment_alignment: Some(true),
        start_with_sap: Some(1),
        lang: None,
        base_url: None,
        segment_template: None,
        representations,
    };

    Mpd {
        mpd_type: if all_ended {
            MpdType::Static
        } else {
            MpdType::Dynamic
        },
        profiles: "urn:mpeg:dash:profile:isoff-live:2011,urn:mpeg:dash:profile:cmaf:2019"
            .to_owned(),
        min_buffer_time: IsoDuration::from_millis(part_target_ms.max(250)),
        media_presentation_duration: all_ended
            .then(|| IsoDuration::from_millis(total_duration_ms.max(target_seg_ms))),
        availability_start_time: (!all_ended).then(|| format_iso_utc(ast_ms)),
        publish_time: (!all_ended).then(|| format_iso_utc(now_ms)),
        minimum_update_period: (!all_ended)
            .then(|| IsoDuration::from_millis(part_target_ms.max(250))),
        time_shift_buffer_depth: (!all_ended)
            .then(|| IsoDuration::from_millis(window_duration_ms.max(2000))),
        suggested_presentation_delay: (!all_ended)
            .then(|| IsoDuration::from_millis(part_target_ms.saturating_mul(2).max(500))),
        base_url: None,
        service_descriptions: if all_ended {
            Vec::new()
        } else {
            vec![ServiceDescription {
                id: Some("ll-dash".to_owned()),
                latency: Some(Latency {
                    target_ms: Some(part_target_ms.saturating_mul(3).max(500)),
                    min_ms: Some(part_target_ms.max(100)),
                    max_ms: Some(target_seg_ms.max(2000)),
                }),
            }]
        },
        utc_timings: if all_ended {
            Vec::new()
        } else {
            vec![UtcTiming {
                scheme_id_uri: "urn:mpeg:dash:utc:direct:2014".to_owned(),
                value: Some(format_iso_utc(now_ms)),
            }]
        },
        periods: vec![Period {
            id: Some("p0".to_owned()),
            start: Some(IsoDuration::from_millis(0)),
            duration: None,
            base_url: None,
            adaptation_sets: vec![adaptation_set],
        }],
    }
}

fn format_iso_utc(unix_ms: i64) -> String {
    DateTime::from_timestamp_millis(unix_ms)
        .unwrap_or(DateTime::UNIX_EPOCH)
        .to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}
