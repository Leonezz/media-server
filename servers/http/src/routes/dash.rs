//! MPEG-DASH & Low-Latency DASH (LL-DASH over CMAF) HTTP route handlers.

use std::time::{SystemTime, UNIX_EPOCH};

use axum::{
    body::Body,
    extract::State,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, SecondsFormat};
use futures::StreamExt;

use dash_formats::{
    mpd::Mpd,
    types::{
        AdaptationSet, ContentType, IsoDuration, Latency, MpdType, Period, Representation,
        SegmentTemplate, ServiceDescription, UtcTiming,
    },
};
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

use super::media::{Dash, DashAsset, encode_path_segment, format_playback_query_suffix};

const MIME_MPD: &str = "application/dash+xml";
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
    dash: Dash,
) -> HttpServerResult<Response> {
    let _ = dash.has_path_layer;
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

            let mut snapshots = Vec::new();
            let mut any_auth_denied = false;
            let mut last_permitted_err: Option<CmafPackagerError> = None;

            if !simulcast_rids.is_empty() {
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
                            PlayProtocol::DASH,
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
                    match handle.wait_ready(&sub_grant).await {
                        Ok(()) => {
                            if let Some(snap) = handle.dash_snapshot() {
                                snapshots.push((
                                    rid.clone(),
                                    Some(format!("layers/{}/", encode_path_segment(rid))),
                                    snap,
                                ));
                            } else {
                                record_simulcast_err(
                                    &mut last_permitted_err,
                                    CmafPackagerError::NotFound,
                                );
                            }
                        }
                        Err(err) => {
                            record_simulcast_err(&mut last_permitted_err, err);
                        }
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
                    .map(|layer| format!("layers/{}/", encode_path_segment(layer)));
                snapshots.push((rep_id, base_url, snap));
            }

            if snapshots.is_empty() {
                if let Some(err) = last_permitted_err {
                    return Err(err.into());
                }
                if any_auth_denied {
                    return Err(StatusCode::FORBIDDEN.into());
                }
                return Err(StatusCode::NOT_FOUND.into());
            }

            let query_suffix = format_playback_query_suffix(intent.options.tracks(), None);
            let mpd = build_mpd(snapshots, &query_suffix);
            let body = mpd.to_xml();
            CmafPackagerObs::record_egress_bytes(&ctx.observability, "dash", body.len() as u64);
            Ok((
                [
                    (header::CONTENT_TYPE, MIME_MPD),
                    (header::CACHE_CONTROL, "private, no-cache, no-store"),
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
                    (header::CACHE_CONTROL, "private, no-store"),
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
                            (header::CACHE_CONTROL, "private, no-store"),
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
                            (header::CACHE_CONTROL, "private, no-store"),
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
    query_suffix: &str,
) -> Mpd {
    let all_ended = entries.iter().all(|(_, _, s)| s.ended);
    let any_video = entries.iter().any(|(_, _, s)| s.init.has_video);
    let any_audio = entries.iter().any(|(_, _, s)| s.init.has_audio);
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
        .unwrap_or(1);

    let representations: Vec<Representation> = entries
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
            let pto = if all_ended {
                snap.timeline.first().and_then(|e| e.t).filter(|&t| t > 0)
            } else {
                None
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
                    initialization: Some(format!("init.mp4{query_suffix}")),
                    media: Some(format!("seg_$Number$.m4s{query_suffix}")),
                    presentation_time_offset: pto,
                    availability_time_offset: ato,
                    availability_time_complete: live.then_some(false),
                    timeline: snap.timeline,
                }),
            }
        })
        .collect();

    let segment_alignment = Some(representations.len() <= 1);
    let content_type = match (any_video, any_audio) {
        (true, true) => ContentType::Muxed,
        (true, false) => ContentType::Video,
        (false, _) => ContentType::Audio,
    };
    let profiles = if any_video && any_audio {
        "urn:mpeg:dash:profile:isoff-live:2011".to_owned()
    } else {
        "urn:mpeg:dash:profile:isoff-live:2011,urn:mpeg:dash:profile:cmaf:2019".to_owned()
    };

    let adaptation_set = AdaptationSet {
        id: Some(0),
        content_type: Some(content_type),
        mime_type: Some(if any_video { "video/mp4" } else { "audio/mp4" }.to_owned()),
        codecs: None,
        segment_alignment,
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
        profiles,
        min_buffer_time: IsoDuration::from_millis(part_target_ms.max(250)),
        media_presentation_duration: all_ended
            .then(|| IsoDuration::from_millis(window_duration_ms.max(1))),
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
