//! MPEG-DASH & Low-Latency DASH (LL-DASH over CMAF) HTTP route handlers.

use std::time::{SystemTime, UNIX_EPOCH};

use axum::{
    Extension,
    body::Body,
    extract::State,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, SecondsFormat};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use codec_common::audio::{Ac3Config, AudioConfig};
use dash_formats::{
    mpd::Mpd,
    types::{
        AdaptationSet, AudioChannelConfiguration, AudioSamplingRate, ContentType, EventStream,
        InbandEventStream, IsoDuration, Latency, MpdType, Period, Representation, Role,
        SegmentTemplate, ServiceDescription, UtcTiming,
    },
};
use futures::{TryStreamExt, stream};
use iana_formats::media_types::{APPLICATION_MP4, AUDIO_MP4, MediaTypeStatic, VIDEO_MP4};
use mp4_adapter::cmaf::CmafMediaTrack;

use crate::{
    errors::{HttpServerError, HttpServerResult},
    server::{HttpServerContext, delivery::WindowRequest},
    sessions::{
        PlaybackLifetime,
        cmaf_packager::{
            DashSegmentStream, DashWindowSnapshot, dash_content_protections,
            errors::CmafPackagerError,
        },
    },
};

use super::manifest::{bind_window, collect_layers, instance_base, segment_headers};
use super::media::{Dash, DashAsset, DashProfile, dash_track_prefix, format_playback_query_suffix};

const MIME_MPD: &str = "application/dash+xml";

pub(crate) async fn serve(
    State(ctx): State<HttpServerContext>,
    delivery: Option<Extension<WindowRequest>>,
    dash: Dash,
) -> HttpServerResult<Response> {
    let request = dash.request;
    let intent = request.payload();
    let profile = dash.profile;

    match dash.asset {
        DashAsset::Manifest => {
            let query_suffix = format_playback_query_suffix(intent.options.tracks(), None);
            let snapshots = collect_layers(
                &ctx,
                request,
                profile.format(),
                |handle, authorized| async move {
                    let layer = authorized.payload().options.preferred_layer();
                    handle.wait_ready(authorized.grant()).await?;
                    let snapshot = handle.dash_snapshot().ok_or(CmafPackagerError::NotFound)?;
                    let base = instance_base(layer, handle.instance_id());
                    Ok((layer.unwrap_or("main").to_owned(), base, snapshot))
                },
            )
            .await?;

            let mpd = build_mpd(profile, snapshots, &query_suffix)?;
            let body = render_manifest(&mpd)?;
            Ok((
                [
                    (header::CONTENT_TYPE, MIME_MPD),
                    (header::CACHE_CONTROL, "private, no-cache, no-store"),
                ],
                body,
            )
                .into_response())
        }
        asset => {
            let instance_id = dash.instance_id.as_deref().ok_or(StatusCode::NOT_FOUND)?;
            let window =
                ctx.cmaf_packager
                    .resolve_by_instance(&request, instance_id, profile.format())?;
            let handle = bind_window(window, delivery);
            let grant = request.grant();
            let projected = match asset {
                DashAsset::InitSegment(track) | DashAsset::MediaSegment(_, track) => track,
                _ => None,
            };
            // First authorize the exact shared window. The asset name can only
            // narrow that window, never select another layer or publication.
            let view = if let Some(kind) = projected {
                let init = handle.get_init(grant).await?;
                if !(init.has_video && init.has_audio) {
                    return Err(StatusCode::NOT_FOUND.into());
                }
                Some(init.single_track(kind).map_err(CmafPackagerError::from)?)
            } else {
                None
            };
            let headers = || -> HttpServerResult<_> {
                let mime = match asset {
                    DashAsset::SubtitleInitSegment | DashAsset::SubtitleMediaSegment(_) => {
                        APPLICATION_MP4::MIME_TYPE
                    }
                    _ => match projected {
                        Some(CmafMediaTrack::Audio) => AUDIO_MP4::MIME_TYPE,
                        Some(CmafMediaTrack::Video) => VIDEO_MP4::MIME_TYPE,
                        None => handle.init_mime()?,
                    },
                };
                Ok(segment_headers(mime))
            };
            let bytes = match asset {
                DashAsset::InitSegment(_) => match view {
                    Some((_, bytes)) => bytes,
                    None => handle.get_init(grant).await?.bytes,
                },
                DashAsset::SubtitleInitSegment => handle.get_subtitle_init(grant)?,
                DashAsset::SubtitleMediaSegment(msn) => {
                    handle.wait_ready(grant).await?;
                    handle.get_subtitle_cmaf(msn, grant)?
                }
                DashAsset::MediaSegment(msn, _) => {
                    let segment = handle.open_dash_segment(msn, projected, grant).await?;
                    let body = match (segment, view) {
                        (DashSegmentStream::Complete(bytes), None) => Body::from(bytes),
                        (DashSegmentStream::Complete(bytes), Some((track, _))) => {
                            Body::from_stream(stream::iter(track.media(bytes)))
                        }
                        (DashSegmentStream::Chunked(chunks), None) => Body::from_stream(chunks),
                        (DashSegmentStream::Chunked(chunks), Some((track, _))) => {
                            let projected = chunks.map_ok(move |bytes| {
                                stream::iter(
                                    track.media(bytes).map(|r| r.map_err(std::io::Error::other)),
                                )
                            });
                            Body::from_stream(projected.try_flatten())
                        }
                    };
                    let lifetime = PlaybackLifetime {
                        expires_at: grant.expires_at,
                        shutdown: None,
                    };
                    return Ok((Extension(lifetime), headers()?, body).into_response());
                }
                DashAsset::Manifest => unreachable!(),
            };
            Ok((headers()?, bytes).into_response())
        }
    }
}

fn render_manifest(mpd: &Mpd) -> HttpServerResult<String> {
    mpd.try_to_xml()
        .ctx(HttpServerError::DashManifest, |error| {
            frame!("dash.manifest", periods = mpd.periods.len()).with_reason(error.diagnostic())
        })
}

fn ac3_channel_configuration(config: &Ac3Config) -> AudioChannelConfiguration {
    // ETSI TS 102 366 I.1.2.1 and Table E.1.4. The mask describes output
    // positions only. dac3 still distinguishes dual mono from stereo.
    const POSITIONS: [u16; 8] = [
        0xA000, 0x4000, 0xA000, 0xE000, 0xA100, 0xE100, 0xB800, 0xF800,
    ];
    let mask = POSITIONS[usize::from(config.acmod())] | u16::from(config.lfeon());
    AudioChannelConfiguration {
        scheme_id_uri: "tag:dolby.com,2014:dash:audio_channel_configuration:2011".to_owned(),
        value: Some(format!("{mask:04X}")),
        id: None,
    }
}

/// $Number$ is a continuous ordinal within one representation. Explicit
/// timestamps express media gaps without skipping available earlier samples.
struct TrackTimeline {
    timescale: u64,
    bandwidth: u64,
    start_number: u64,
    starts_with_sap: bool,
    timeline: Vec<dash_formats::types::SegmentTimelineEntry>,
}

fn track_timeline(snap: &DashWindowSnapshot, kind: CmafMediaTrack) -> Option<TrackTimeline> {
    let mut spans = snap.tracks.iter().filter_map(|s| s.get(kind)).peekable();
    let timescale = u64::from(spans.peek()?.timescale);
    let mut own = 0u128;
    let mut starts_with_sap = true;
    let timeline = spans
        .map(|span| {
            own += span.payload_bytes as u128;
            starts_with_sap &= span.starts_with_sync_sample;
            dash_formats::types::SegmentTimelineEntry {
                t: Some(span.start),
                d: Some(span.end - span.start),
                ..Default::default()
            }
        })
        .collect();
    let (start_number, bandwidth) = if snap.init.has_video && snap.init.has_audio {
        // Apportion measured bitrate, including container overhead, across
        // both tracks of the same authorized source window.
        let total = snap
            .tracks
            .iter()
            .flat_map(|s| [s.video, s.audio])
            .flatten()
            .map(|s| s.payload_bytes as u128)
            .sum::<u128>();
        let bps = (u128::from(snap.bandwidth_bps) * own).div_ceil(total.max(1));
        (snap.track_numbers.get(kind), (bps as u64).max(1))
    } else {
        (snap.start_number, snap.bandwidth_bps)
    };
    Some(TrackTimeline {
        timescale,
        bandwidth,
        start_number,
        starts_with_sap,
        timeline,
    })
}

fn build_mpd(
    profile: DashProfile,
    entries: Vec<(String, String, DashWindowSnapshot)>,
    query_suffix: &str,
) -> HttpServerResult<Mpd> {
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
        .unwrap_or(1);

    let cenc_protections = entries
        .iter()
        .find_map(|(_, _, s)| s.init.cenc.as_ref())
        .map(dash_content_protections)
        .unwrap_or_default();
    let has_inband_scte35 = entries.iter().any(|(_, _, s)| s.has_inband_scte35);
    let subtitle_entry = entries.iter().find_map(|(_, base, s)| {
        s.subtitle.as_ref().map(|sub| {
            (
                base.clone(),
                sub.clone(),
                s.start_number,
                s.timeline.clone(),
            )
        })
    });

    let profiles = dash_formats::mpd::ISOFF_LIVE_PROFILE.to_owned();
    let asset_prefix = profile.asset_prefix();
    let low_latency = profile == DashProfile::Cmaf;
    let mut adaptation_sets = Vec::new();
    for kind in [CmafMediaTrack::Video, CmafMediaTrack::Audio] {
        let video = kind == CmafMediaTrack::Video;
        let (content_type, mime) = if video {
            (ContentType::Video, VIDEO_MP4::MIME_TYPE)
        } else {
            (ContentType::Audio, AUDIO_MP4::MIME_TYPE)
        };
        let mut representations = Vec::new();
        let mut all_independent = true;
        for (id, base_url, snap) in &entries {
            let present = if video {
                snap.init.has_video
            } else {
                snap.init.has_audio
            };
            if !present {
                continue;
            }
            let projection = (snap.init.has_video && snap.init.has_audio).then_some(kind);
            let Some(TrackTimeline {
                timescale,
                bandwidth,
                start_number,
                starts_with_sap,
                timeline,
            }) = track_timeline(snap, kind)
            else {
                continue;
            };
            all_independent &= starts_with_sap;
            let prefix = dash_track_prefix(projection);
            let live = low_latency && !snap.ended;
            let ato = live.then(|| {
                ((snap.target_seg_ms.saturating_sub(snap.part_target_ms)) as f64) / 1000.0
            });
            let audio = snap.init.audio_config.as_deref().filter(|_| !video);
            // The compatibility sample rate in mp4a need not be the output clock.
            let audio_sampling_rate = audio
                .map(AudioConfig::audio_format)
                .transpose()
                .ctx(HttpServerError::DashManifest, |error| {
                    frame!("dash.audio_sampling_rate").with_reason(error.diagnostic())
                })?
                .map(|format| AudioSamplingRate::Single(format.sample_rate.as_hz()));
            let dimensions = snap.init.video_dimensions.filter(|_| video);
            let codecs = if video {
                snap.init.video_codec_rfc6381.clone()
            } else {
                snap.init.audio_codec_rfc6381.clone()
            };
            representations.push(Representation {
                id: if !video && any_video {
                    format!("audio:{id}")
                } else {
                    id.clone()
                },
                bandwidth,
                codecs,
                mime_type: Some(mime.to_owned()),
                width: dimensions.map(|(w, _)| w),
                height: dimensions.map(|(_, h)| h),
                frame_rate: None,
                audio_sampling_rate,
                audio_channel_configurations: match audio {
                    Some(AudioConfig::Ac3(cfg)) => vec![ac3_channel_configuration(cfg)],
                    _ => Vec::new(),
                },
                content_protections: Vec::new(),
                inband_event_streams: Vec::new(),
                base_url: Some(base_url.clone()),
                segment_base: None,
                segment_template: Some(SegmentTemplate {
                    timescale,
                    has_timescale: true,
                    duration: None,
                    start_number,
                    has_start_number: true,
                    initialization: Some(format!("{asset_prefix}{prefix}init.mp4{query_suffix}")),
                    media: Some(format!(
                        "{asset_prefix}{prefix}seg_$Number$.m4s{query_suffix}"
                    )),
                    availability_time_offset: ato,
                    availability_time_complete: live.then_some(false),
                    timeline,
                    ..Default::default()
                }),
            });
            // A publication has one audio track regardless of its video RID.
            // Take it from an already authorized, successfully loaded layer.
            if !video {
                break;
            }
        }
        if representations.is_empty() {
            continue;
        }
        adaptation_sets.push(AdaptationSet {
            id: Some(if video || !any_video { 0 } else { 1 }),
            content_type: Some(content_type),
            mime_type: Some(mime.to_owned()),
            codecs: None,
            frame_rate: None,
            audio_sampling_rate: None,
            audio_channel_configurations: Vec::new(),
            content_protections: cenc_protections.clone(),
            roles: Vec::new(),
            inband_event_streams: if has_inband_scte35 && (video || !any_video) {
                vec![InbandEventStream {
                    scheme_id_uri: scte35_formats::SCTE35_SCHEME_ID_URI.to_owned(),
                    value: Some("1".to_owned()),
                }]
            } else {
                Vec::new()
            },
            segment_alignment: Some(representations.len() <= 1),
            start_with_sap: all_independent.then_some(1),
            lang: None,
            base_url: None,
            segment_base: None,
            segment_template: None,
            representations,
        });
    }
    if let Some((base_url, sub, start_number, timeline)) = subtitle_entry {
        adaptation_sets.push(AdaptationSet {
            id: Some(2),
            content_type: Some(ContentType::Text),
            mime_type: Some(APPLICATION_MP4::MIME_TYPE.to_owned()),
            codecs: Some(sub.codec.to_owned()),
            frame_rate: None,
            audio_sampling_rate: None,
            audio_channel_configurations: Vec::new(),
            content_protections: Vec::new(),
            roles: vec![Role {
                scheme_id_uri: "urn:mpeg:dash:role:2011".to_owned(),
                value: Some("subtitle".to_owned()),
            }],
            inband_event_streams: Vec::new(),
            segment_alignment: Some(true),
            start_with_sap: Some(1),
            lang: sub.language,
            base_url: None,
            segment_base: None,
            segment_template: None,
            representations: vec![Representation {
                id: "sub".to_owned(),
                bandwidth: sub.bandwidth_bps,
                codecs: Some(sub.codec.to_owned()),
                mime_type: Some(APPLICATION_MP4::MIME_TYPE.to_owned()),
                width: None,
                height: None,
                frame_rate: None,
                audio_sampling_rate: None,
                audio_channel_configurations: Vec::new(),
                content_protections: Vec::new(),
                inband_event_streams: Vec::new(),
                base_url: Some(base_url),
                segment_base: None,
                segment_template: Some(SegmentTemplate {
                    timescale: 1000,
                    has_timescale: true,
                    duration: None,
                    start_number,
                    has_start_number: true,
                    initialization: Some(format!("{asset_prefix}sub_init.mp4{query_suffix}")),
                    media: Some(format!("{asset_prefix}sub_seg_$Number$.m4s{query_suffix}")),
                    availability_time_offset: None,
                    availability_time_complete: None,
                    timeline,
                    ..Default::default()
                }),
            }],
        });
    }
    // Only rendered representations determine the origin. Do not let a
    // duplicate audio layer or a track with no samples shift the Period.
    let (origin_ms, presentation_duration_ms) = if all_ended {
        align_ended_period(&mut adaptation_sets).unwrap_or((0, window_duration_ms))
    } else {
        (0, window_duration_ms)
    };
    let shared_pto = (origin_ms > 0).then_some(origin_ms);
    let mut period_events = Vec::new();
    for (_, _, snap) in &entries {
        for ev in &snap.events {
            let mut aligned = ev.clone();
            if let Some(pto) = shared_pto {
                let raw_pt = aligned.presentation_time.unwrap_or(0);
                if raw_pt < pto {
                    if let Some(dur) = aligned.duration {
                        let end = raw_pt.saturating_add(dur);
                        if end <= pto {
                            continue;
                        }
                        aligned.duration = Some(end - pto);
                        aligned.presentation_time = Some(0);
                    } else {
                        continue;
                    }
                } else {
                    aligned.presentation_time = Some(raw_pt - pto);
                }
            }
            if !period_events.contains(&aligned) {
                period_events.push(aligned);
            }
        }
    }
    let event_streams = if period_events.is_empty() {
        Vec::new()
    } else {
        vec![EventStream {
            scheme_id_uri: scte35_formats::SCTE35_SCHEME_ID_URI.to_owned(),
            value: Some("1".to_owned()),
            timescale: Some(1000),
            events: period_events,
        }]
    };

    Ok(Mpd {
        mpd_type: if all_ended {
            MpdType::Static
        } else {
            MpdType::Dynamic
        },
        profiles,
        min_buffer_time: IsoDuration::from_millis(if low_latency {
            part_target_ms.max(250)
        } else {
            target_seg_ms
        }),
        media_presentation_duration: all_ended
            .then(|| IsoDuration::from_millis(presentation_duration_ms.max(1))),
        availability_start_time: (!all_ended).then(|| format_iso_utc(ast_ms)),
        publish_time: (!all_ended).then(|| format_iso_utc(now_ms)),
        minimum_update_period: (!all_ended)
            .then(|| IsoDuration::from_millis(part_target_ms.max(250))),
        time_shift_buffer_depth: (!all_ended)
            .then(|| IsoDuration::from_millis(window_duration_ms.max(2000))),
        suggested_presentation_delay: (!all_ended).then(|| {
            IsoDuration::from_millis(if low_latency {
                part_target_ms.saturating_mul(2).max(500)
            } else {
                target_seg_ms.saturating_mul(2)
            })
        }),
        base_url: None,
        service_descriptions: if all_ended || !low_latency {
            Vec::new()
        } else {
            vec![ServiceDescription {
                id: 0,
                scopes: Vec::new(),
                latencies: vec![Latency {
                    reference_id: None,
                    target_ms: Some(part_target_ms.saturating_mul(3).max(500)),
                    min_ms: Some(part_target_ms.max(100)),
                    max_ms: Some(target_seg_ms.max(2000)),
                }],
            }]
        },
        utc_timings: if all_ended {
            Vec::new()
        } else {
            vec![UtcTiming {
                scheme_id_uri: UtcTiming::DIRECT_2014.to_owned(),
                value: Some(format_iso_utc(now_ms)),
            }]
        },
        periods: vec![Period {
            id: Some("p0".to_owned()),
            start: Some(IsoDuration::from_millis(0)),
            duration: None,
            base_url: None,
            segment_base: None,
            segment_template: None,
            service_descriptions: Vec::new(),
            event_streams,
            adaptation_sets,
        }],
    })
}

/// Keep the earliest retained presentation time as one rational origin.
/// Floor only the PTO on each track's native clock so no leading sample is
/// cut off. Round the Period end outward once, after applying those offsets.
fn align_ended_period(sets: &mut [AdaptationSet]) -> Option<(u64, u64)> {
    let (first, scale) = sets
        .iter()
        .flat_map(|set| &set.representations)
        .filter_map(|rep| {
            let tpl = rep.segment_template.as_ref()?;
            Some((tpl.timeline.first()?.t?, tpl.timescale))
        })
        .min_by(|&(a, sa), &(b, sb)| {
            (u128::from(a) * u128::from(sb)).cmp(&(u128::from(b) * u128::from(sa)))
        })?;
    let offset = |timescale: u64| {
        let ticks = u128::from(first) * u128::from(timescale) / u128::from(scale);
        u64::try_from(ticks).unwrap_or(u64::MAX)
    };
    let mut duration_ms = 0u128;
    for tpl in sets
        .iter_mut()
        .flat_map(|set| &mut set.representations)
        .filter_map(|rep| rep.segment_template.as_mut())
    {
        let pto = offset(tpl.timescale);
        tpl.presentation_time_offset = (pto != 0).then_some(pto);
        // We emit explicit, uncompressed S entries, one per available segment.
        let last = tpl.timeline.last()?;
        let end = last.t?.saturating_add(last.d?);
        let ticks = u128::from(end.saturating_sub(pto));
        duration_ms = duration_ms.max((ticks * 1_000).div_ceil(u128::from(tpl.timescale)));
    }
    Some((
        offset(1_000),
        u64::try_from(duration_ms).unwrap_or(u64::MAX),
    ))
}

fn format_iso_utc(unix_ms: i64) -> String {
    DateTime::from_timestamp_millis(unix_ms)
        .unwrap_or(DateTime::UNIX_EPOCH)
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;
    use dash_formats::types::SegmentTimelineEntry;
    use mp4_adapter::cmaf::CmafInitSegment;
    use tokio_util::bytes::Bytes;

    fn dummy_snapshot(
        bandwidth_bps: u64,
        start_number: u64,
        first_t: u64,
        durations: &[u64],
    ) -> DashWindowSnapshot {
        let mut cur = first_t;
        let mut timeline = Vec::with_capacity(durations.len());
        for &d in durations {
            timeline.push(SegmentTimelineEntry {
                t: Some(cur),
                d: Some(d),
                ..Default::default()
            });
            cur += d;
        }
        DashWindowSnapshot {
            track_numbers: Default::default(),
            tracks: timeline
                .iter()
                .map(|entry| {
                    let start = entry.t.unwrap();
                    let span = |payload_bytes| mp4_adapter::cmaf::CmafTrackSpan {
                        timescale: 1000,
                        start,
                        end: start + entry.d.unwrap(),
                        payload_bytes,
                        starts_with_sync_sample: true,
                    };
                    mp4_adapter::cmaf::CmafTrackSpans {
                        video: Some(span(10)),
                        audio: Some(span(1)),
                    }
                })
                .collect(),
            init: CmafInitSegment {
                bytes: Bytes::new(),
                has_video: true,
                has_audio: false,
                video_codec_rfc6381: None,
                audio_codec_rfc6381: None,
                audio_config: None,
                video_dimensions: Some((1280, 720)),
                cenc: None,
            },
            bandwidth_bps,
            availability_start_unix_ms: 1_700_000_000_000,
            start_number,
            timeline,
            ended: true,
            target_seg_ms: 2000,
            part_target_ms: 250,
            window_duration_ms: cur.saturating_sub(first_t).max(1),
            events: Vec::new(),
            has_inband_scte35: false,
            subtitle: None,
        }
    }

    #[test]
    fn ac3_describes_speaker_positions_even_when_channel_counts_match() {
        for (mode, lfe, mask) in [
            (1, false, "4000"), // C
            (2, false, "A000"), // L R
            (3, false, "E000"), // L C R
            (4, false, "A100"), // L R Cs
            (6, true, "B801"),  // L R Ls Rs LFE
            (7, false, "F800"), // L C R Ls Rs
        ] {
            let config = Ac3Config::try_new(0, 8, 0, mode, lfe, 10).unwrap();
            let descriptor = ac3_channel_configuration(&config);
            assert_eq!(descriptor.value.as_deref(), Some(mask));
        }
    }

    #[test]
    fn manifest_uses_the_signalled_sbr_clock_even_for_unsupported_decoder_configs() {
        use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;

        for (raw, hz) in [
            (&[0x2e, 0x17, 0x80, 0x1c, 0xb6, 0x08, 0][..], 14_700),
            (&[0x2b, 0x11, 0x89, 0, 0], 48_000),
        ] {
            let mut snapshot = dummy_snapshot(42, 1, 0, &[1000]);
            let asc = AudioSpecificConfig::parse(raw).unwrap();
            snapshot.init.has_audio = true;
            snapshot.init.audio_config = Some(AudioConfig::from(asc).into());
            let mpd = build_mpd(
                DashProfile::Cmaf,
                vec![("main".into(), "stream/".into(), snapshot)],
                "",
            )
            .unwrap();
            let rep = &mpd.periods[0].adaptation_sets[1].representations[0];
            assert_eq!(rep.audio_sampling_rate, Some(AudioSamplingRate::Single(hz)));
        }
    }

    #[test]
    fn manifest_keeps_the_decoder_error_if_the_output_clock_is_missing() {
        use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
        use codec_common::errors::CodecCommonError;
        use yams_diagnostics::{DiagnosticReport, find_source};

        let mut snapshot = dummy_snapshot(42, 1, 0, &[1000]);
        // A complete ASC with a reserved rate index has no output clock.
        let asc = AudioSpecificConfig::parse(&[0x16, 0x90]).unwrap();
        snapshot.init.has_audio = true;
        snapshot.init.audio_config = Some(AudioConfig::from(asc).into());
        let error = build_mpd(
            DashProfile::Cmaf,
            vec![("main".into(), "stream/".into(), snapshot)],
            "",
        )
        .unwrap_err();
        assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(matches!(
            find_source::<CodecCommonError>(&error),
            Some(CodecCommonError::InvalidSamplingFrequencyIndex(13))
        ));
        assert_eq!(
            DiagnosticReport::capture(&error).code(),
            "codec.invalid_sampling_frequency"
        );
    }

    #[test]
    fn manifest_output_keeps_the_xml_error_and_never_displays_the_value() {
        use dash_formats::errors::DashFormatError;
        use yams_diagnostics::{DiagnosticReport, find_source};
        let mut mpd = build_mpd(
            DashProfile::Cmaf,
            vec![(
                "main".into(),
                "stream/".into(),
                dummy_snapshot(42, 1, 0, &[1000]),
            )],
            "",
        )
        .unwrap();
        mpd.profiles = "PRIVATE\0".into();
        let error = render_manifest(&mpd).unwrap_err();
        assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(matches!(
            find_source::<DashFormatError>(&error),
            Some(DashFormatError::InvalidXmlValue {
                context: "MPD@profiles"
            })
        ));
        let report = DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "dash.invalid_xml_value");
        assert!(
            report.to_string().contains("element=MPD")
                && report.to_string().contains("field=profiles")
        );
        assert!(!report.truncated());
        assert!(!format!("{error:?} {error} {report}").contains("PRIVATE"));
    }

    #[test]
    fn track_timelines_use_presentation_ticks_and_preserve_audio_before_a_gap() {
        use mp4_adapter::cmaf::{CmafTrackSpan, CmafTrackSpans};
        let mut snapshot = dummy_snapshot(1_000_000, 0, 0, &[1000, 1000, 1000]);
        snapshot.init.has_audio = true;
        let span = |timescale, start, end| CmafTrackSpan {
            timescale,
            start,
            end,
            payload_bytes: 30,
            starts_with_sync_sample: true,
        };
        snapshot.tracks = vec![
            CmafTrackSpans {
                video: Some(span(90_000, 7_201, 97_201)),
                audio: Some(span(44_100, 14_509, 40_001)),
            },
            CmafTrackSpans {
                video: Some(CmafTrackSpan {
                    starts_with_sync_sample: false,
                    ..span(90_000, 97_201, 187_201)
                }),
                audio: None,
            },
            CmafTrackSpans {
                video: Some(span(90_000, 187_201, 277_201)),
                audio: Some(span(44_100, 101_430, 139_006)),
            },
        ];
        let mpd = build_mpd(
            DashProfile::Cmaf,
            vec![("main".into(), "stream/".into(), snapshot)],
            "",
        )
        .unwrap();
        let sets = &mpd.periods[0].adaptation_sets;
        assert_eq!(sets[0].start_with_sap, None);
        assert_eq!(sets[1].start_with_sap, Some(1));
        let video = sets[0].representations[0]
            .segment_template
            .as_ref()
            .unwrap();
        let audio = sets[1].representations[0]
            .segment_template
            .as_ref()
            .unwrap();
        assert_eq!(
            (video.timescale, video.presentation_time_offset),
            (90_000, Some(7_201))
        );
        assert_eq!(
            (audio.timescale, audio.presentation_time_offset),
            (44_100, Some(3_528))
        );
        assert_eq!((video.timeline.len(), audio.timeline.len()), (3, 2));
        assert_eq!(audio.start_number, 0);
        assert_eq!(audio.timeline[0].t, Some(14_509));
        assert_eq!(audio.timeline[0].d, Some(25_492));
        assert_eq!(audio.timeline[1].t, Some(101_430));
        assert_eq!(audio.timeline[1].d, Some(37_576));
        assert_eq!(
            mpd.media_presentation_duration,
            Some(IsoDuration::from_millis(3_073))
        );
        let xml = mpd.try_to_xml().unwrap();
        assert_eq!(dash_formats::parser::parse_mpd(&xml).unwrap(), mpd);
    }

    #[test]
    fn ended_simulcast_mpd_uses_single_shared_pto_and_spanning_presentation_duration() {
        // `low` retained [2000..9000) (7s), `high` retained [4000..10000) (6s).
        // Shared Period origin MUST be `shared_pto = 2000` on BOTH representations,
        // and `mediaPresentationDuration` MUST span `10000 - 2000 = 8000ms` (`PT8S`)!
        let entries = vec![
            (
                "high".to_owned(),
                "layers/high/instances/1/".to_owned(),
                dummy_snapshot(2_000_000, 2, 4_000, &[2_000, 2_000, 2_000]),
            ),
            (
                "low".to_owned(),
                "layers/low/instances/2/".to_owned(),
                dummy_snapshot(500_000, 1, 2_000, &[2_000, 2_000, 3_000]),
            ),
        ];
        let mpd = build_mpd(DashProfile::Cmaf, entries, "").unwrap();
        assert_eq!(mpd.mpd_type, MpdType::Static);
        assert_eq!(
            mpd.media_presentation_duration
                .and_then(|d| d.as_secs_f64()),
            Some(8.0)
        );
        let reps = &mpd.periods[0].adaptation_sets[0].representations;
        assert_eq!(reps.len(), 2);
        for rep in reps {
            assert_eq!(
                rep.segment_template
                    .as_ref()
                    .unwrap()
                    .presentation_time_offset,
                Some(2_000)
            );
        }
        let xml = mpd.try_to_xml().unwrap();
        assert_eq!(dash_formats::parser::parse_mpd(&xml).unwrap(), mpd);
    }

    #[test]
    fn event_stream_presentation_time_aligns_with_nonzero_shared_pto() {
        use dash_formats::types::DashEvent;

        let mut ended_snap = dummy_snapshot(1_000_000, 5, 10_000, &[2_000, 2_000, 2_000]);
        ended_snap.events = vec![
            DashEvent {
                id: Some("before".to_owned()),
                presentation_time: Some(5_000),
                duration: Some(1_000),
                content: Some("AQID".to_owned()),
            },
            DashEvent {
                id: Some("end_at_pto".to_owned()),
                presentation_time: Some(9_000),
                duration: Some(1_000),
                content: Some("AwQ=".to_owned()),
            },
            DashEvent {
                id: Some("overlap".to_owned()),
                presentation_time: Some(9_000),
                duration: Some(3_000),
                content: Some("BAUG".to_owned()),
            },
            DashEvent {
                id: Some("inside".to_owned()),
                presentation_time: Some(12_000),
                duration: Some(3_000),
                content: Some("BwgJ".to_owned()),
            },
            DashEvent {
                id: Some("instant_edge".to_owned()),
                presentation_time: Some(9_999),
                duration: None,
                content: Some("Cg==".to_owned()),
            },
            DashEvent {
                id: Some("instant_at_pto".to_owned()),
                presentation_time: Some(10_000),
                duration: None,
                content: Some("Cw==".to_owned()),
            },
        ];
        ended_snap.has_inband_scte35 = true;
        let mpd = build_mpd(
            DashProfile::Cmaf,
            vec![("main".to_owned(), "stream/".to_owned(), ended_snap.clone())],
            "",
        )
        .unwrap();
        assert_eq!(
            mpd.periods[0].adaptation_sets[0].representations[0]
                .segment_template
                .as_ref()
                .unwrap()
                .presentation_time_offset,
            Some(10_000)
        );
        let events = &mpd.periods[0].event_streams[0].events;
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].id.as_deref(), Some("overlap"));
        assert_eq!(events[0].presentation_time, Some(0));
        assert_eq!(events[0].duration, Some(2_000));
        assert_eq!(events[1].id.as_deref(), Some("inside"));
        assert_eq!(events[1].presentation_time, Some(2_000));
        assert_eq!(events[1].duration, Some(3_000));
        assert_eq!(events[2].id.as_deref(), Some("instant_at_pto"));
        assert_eq!(events[2].presentation_time, Some(0));
        assert_eq!(events[2].duration, None);

        // Live MPD has no shared_pto and leaves event timestamps untouched.
        let mut live_snap = ended_snap;
        live_snap.ended = false;
        let live_mpd = build_mpd(
            DashProfile::Cmaf,
            vec![("main".to_owned(), "stream/".to_owned(), live_snap)],
            "",
        )
        .unwrap();
        assert_eq!(
            live_mpd.periods[0].event_streams[0].events[3].presentation_time,
            Some(12_000)
        );
    }
}
