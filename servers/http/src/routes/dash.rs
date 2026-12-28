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

use base64::Engine as _;
use codec_common::audio::{Ac3Config, AudioConfig};
use dash_formats::{
    mpd::Mpd,
    types::{
        AdaptationSet, AudioChannelConfiguration, AudioSamplingRate, ContentProtection,
        ContentType, EventStream, InbandEventStream, IsoDuration, Latency, MpdType, Period,
        Representation, Role, SegmentTemplate, ServiceDescription, UtcTiming,
    },
};
use mp4_adapter::cenc::format_kid_uuid;

use crate::{
    errors::{HttpServerError, HttpServerResult},
    server::{HttpServerContext, delivery::WindowRequest},
    sessions::{
        PlaybackLifetime,
        cmaf_packager::{DashSegmentStream, DashWindowSnapshot, errors::CmafPackagerError},
    },
};

use super::manifest::{SEGMENT_HEADERS, bind_window, collect_layers, instance_base};
use super::media::{Dash, DashAsset, format_playback_query_suffix};

const MIME_MPD: &str = "application/dash+xml";

pub(crate) async fn serve(
    State(ctx): State<HttpServerContext>,
    delivery: Option<Extension<WindowRequest>>,
    dash: Dash,
) -> HttpServerResult<Response> {
    let request = dash.request;
    let intent = request.payload();

    match dash.asset {
        DashAsset::Manifest => {
            let query_suffix = format_playback_query_suffix(intent.options.tracks(), None);
            let snapshots = collect_layers(&ctx, request, |handle, authorized| async move {
                let layer = authorized.payload().options.preferred_layer();
                handle.wait_ready(authorized.grant()).await?;
                let snapshot = handle.dash_snapshot().ok_or(CmafPackagerError::NotFound)?;
                let base = instance_base(layer, handle.instance_id());
                Ok((layer.unwrap_or("main").to_owned(), base, snapshot))
            })
            .await?;

            let mpd = build_mpd(snapshots, &query_suffix)?;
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
            let window = ctx
                .cmaf_packager
                .resolve_by_instance(&request, instance_id)?;
            let handle = bind_window(window, delivery);
            let grant = request.grant();
            let bytes = match asset {
                DashAsset::InitSegment => handle.get_init(grant).await?.bytes,
                DashAsset::SubtitleInitSegment => handle.get_subtitle_init(grant)?,
                DashAsset::SubtitleMediaSegment(msn) => {
                    handle.wait_ready(grant).await?;
                    handle.get_subtitle_cmaf(msn, grant)?
                }
                DashAsset::MediaSegment(msn) => match handle.open_dash_segment(msn, grant).await? {
                    DashSegmentStream::Complete(bytes) => bytes,
                    DashSegmentStream::Chunked(chunks) => {
                        let lifetime = PlaybackLifetime {
                            expires_at: grant.expires_at,
                            shutdown: None,
                        };
                        return Ok((
                            Extension(lifetime),
                            SEGMENT_HEADERS,
                            Body::from_stream(chunks),
                        )
                            .into_response());
                    }
                },
                DashAsset::Manifest => unreachable!(),
            };
            Ok((SEGMENT_HEADERS, bytes).into_response())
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

fn build_mpd(
    entries: Vec<(String, String, DashWindowSnapshot)>,
    query_suffix: &str,
) -> HttpServerResult<Mpd> {
    let all_ended = entries.iter().all(|(_, _, s)| s.ended);
    let all_independent = entries.iter().all(|(_, _, s)| s.all_segments_independent);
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
    let min_first_t = entries
        .iter()
        .filter_map(|(_, _, s)| s.timeline.first().and_then(|e| e.t))
        .min();
    let max_last_end_t = entries
        .iter()
        .filter_map(|(_, _, s)| timeline_end_ms(&s.timeline))
        .max();
    let shared_pto = if all_ended {
        min_first_t.filter(|&t| t > 0)
    } else {
        None
    };
    let presentation_duration_ms = if all_ended {
        match (min_first_t, max_last_end_t) {
            (Some(first), Some(last_end)) => last_end.saturating_sub(first),
            _ => window_duration_ms,
        }
    } else {
        window_duration_ms
    };

    let cenc_protections: Vec<ContentProtection> = entries
        .iter()
        .find_map(|(_, _, s)| s.init.cenc.as_ref())
        .map(|meta| {
            let mut cps = vec![ContentProtection {
                scheme_id_uri: "urn:mpeg:dash:mp4protection:2011".to_owned(),
                value: Some(meta.scheme.dash_value_str().to_owned()),
                default_kid: Some(format_kid_uuid(&meta.kid)),
                pssh: None,
            }];
            for pssh in &meta.pssh_boxes {
                cps.push(ContentProtection {
                    scheme_id_uri: "urn:uuid:1077efec-c0b2-4d02-ace3-3c1e52e2fb4b".to_owned(),
                    value: None,
                    default_kid: None,
                    pssh: Some(base64::engine::general_purpose::STANDARD.encode(pssh)),
                });
            }
            cps
        })
        .unwrap_or_default();
    let has_inband_scte35 = entries.iter().any(|(_, _, s)| s.has_inband_scte35);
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
            // Use the effective decoder configuration that produced this init segment.
            // The compatibility field in mp4a can be a fraction of the output rate.
            let audio_sampling_rate = snap
                .init
                .audio_config
                .as_deref()
                .map(AudioConfig::audio_format)
                .transpose()
                .ctx(HttpServerError::DashManifest, |error| {
                    frame!("dash.audio_sampling_rate").with_reason(error.diagnostic())
                })?
                .map(|format| AudioSamplingRate::Single(format.sample_rate.as_hz()));
            let ac3 = match snap.init.audio_config.as_deref() {
                Some(AudioConfig::Ac3(cfg)) => Some(cfg),
                _ => None,
            };
            Ok(Representation {
                id,
                bandwidth: snap.bandwidth_bps,
                codecs: snap.init.codecs_attr(),
                mime_type: Some(mime.to_owned()),
                width: snap.init.video_dimensions.map(|(w, _)| w),
                height: snap.init.video_dimensions.map(|(_, h)| h),
                frame_rate: None,
                audio_sampling_rate,
                audio_channel_configurations: ac3
                    .map(ac3_channel_configuration)
                    .into_iter()
                    .collect(),
                content_protections: Vec::new(),
                inband_event_streams: Vec::new(),
                base_url: Some(base_url),
                segment_base: None,
                segment_template: Some(SegmentTemplate {
                    timescale: 1000,
                    has_timescale: true,
                    duration: None,
                    start_number: snap.start_number,
                    has_start_number: true,
                    initialization: Some(format!("init.mp4{query_suffix}")),
                    media: Some(format!("seg_$Number$.m4s{query_suffix}")),
                    presentation_time_offset: shared_pto,
                    availability_time_offset: ato,
                    availability_time_complete: live.then_some(false),
                    timeline: snap.timeline,
                    ..Default::default()
                }),
            })
        })
        .collect::<HttpServerResult<_>>()?;

    let segment_alignment = Some(representations.len() <= 1);
    let content_type = match (any_video, any_audio) {
        (true, true) => ContentType::Muxed,
        (true, false) => ContentType::Video,
        (false, _) => ContentType::Audio,
    };
    // ISO/IEC 23009-1:2026 §§8.12.4.2, 8.12.5 require the CMAF profile's
    // timeline to use the track mdhd clock. This window reports milliseconds
    // even for single-track presentations. The media can still be CMAF.
    let profiles = "urn:mpeg:dash:profile:isoff-live:2011".to_owned();

    let mut adaptation_sets = vec![AdaptationSet {
        id: Some(0),
        content_type: Some(content_type),
        mime_type: Some(if any_video { "video/mp4" } else { "audio/mp4" }.to_owned()),
        codecs: None,
        frame_rate: None,
        audio_sampling_rate: None,
        audio_channel_configurations: Vec::new(),
        content_protections: cenc_protections,
        roles: Vec::new(),
        inband_event_streams: if has_inband_scte35 {
            vec![InbandEventStream {
                scheme_id_uri: scte35_formats::SCTE35_SCHEME_ID_URI.to_owned(),
                value: Some("1".to_owned()),
            }]
        } else {
            Vec::new()
        },
        segment_alignment,
        start_with_sap: all_independent.then_some(1),
        lang: None,
        base_url: None,
        segment_base: None,
        segment_template: None,
        representations,
    }];
    if let Some((base_url, sub, start_number, timeline)) = subtitle_entry {
        adaptation_sets.push(AdaptationSet {
            id: Some(1),
            content_type: Some(ContentType::Text),
            mime_type: Some("application/mp4".to_owned()),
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
                mime_type: Some("application/mp4".to_owned()),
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
                    initialization: Some(format!("sub_init.mp4{query_suffix}")),
                    media: Some(format!("sub_seg_$Number$.m4s{query_suffix}")),
                    presentation_time_offset: shared_pto,
                    availability_time_offset: None,
                    availability_time_complete: None,
                    timeline,
                    ..Default::default()
                }),
            }],
        });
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
        min_buffer_time: IsoDuration::from_millis(part_target_ms.max(250)),
        media_presentation_duration: all_ended
            .then(|| IsoDuration::from_millis(presentation_duration_ms.max(1))),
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
                scheme_id_uri: "urn:mpeg:dash:utc:direct:2014".to_owned(),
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

fn timeline_end_ms(timeline: &[dash_formats::types::SegmentTimelineEntry]) -> Option<u64> {
    if timeline.is_empty() {
        return None;
    }
    let mut cur_t = 0u64;
    let mut max_end = 0u64;
    for entry in timeline {
        let t0 = entry.t.unwrap_or(cur_t);
        let count = entry
            .r
            .filter(|&r| r > 0)
            .map_or(1u64, |r| (r as u64).saturating_add(1));
        cur_t = t0.saturating_add(count.saturating_mul(entry.d?));
        max_end = max_end.max(cur_t);
    }
    Some(max_end)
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
            all_segments_independent: true,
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
            let mpd = build_mpd(vec![("main".into(), "stream/".into(), snapshot)], "").unwrap();
            let rep = &mpd.periods[0].adaptation_sets[0].representations[0];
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
        let error = build_mpd(vec![("main".into(), "stream/".into(), snapshot)], "").unwrap_err();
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
        let mpd = build_mpd(entries, "").unwrap();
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
