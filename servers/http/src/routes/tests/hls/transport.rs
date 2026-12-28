//! The same MP3 publication through independent HLS-TS and DASH ISO BMFF windows.
use super::*;

use codec_common::audio::{Mp3Config, MpegVersion};
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
    nalu::NalUnit,
    pps::Pps,
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
};
use hls_formats::playlist::{HlsPlaylist, MediaPlaylist};
use mpegts_adapter::{DEFAULT_PMT_PID, MpegTsStreamDemuxEngine};
use mpegts_formats::{Pid, TS_PACKET_LEN, TsPacket};
use wire_codec::WireDecode;

const ROOT: &str = "/hls/v1/live/transport/";
const INDEX: &str = "/hls/v1/live/transport/index-ts.m3u8";
const DASH_ROOT: &str = "/dash/v1/live/transport/";
const ISOFF: &str = "/dash/v1/live/transport/manifest-isoff.mpd";

// A single 32x32 red frame encoded by x264 in constrained baseline mode.
fn avc_frames() -> (VideoConfig, VideoFrameUnit) {
    let sps = NalUnit::decode_exact(Bytes::from_static(&[
        0x67, 0x42, 0xc0, 0x0a, 0xda, 0x25, 0xb0, 0x11, 0, 0, 3, 0, 1, 0, 0, 3, 0, 0x32, 0x8f,
        0x12, 0x26, 0xa0,
    ]))
    .unwrap();
    let pps = NalUnit::decode_exact(Bytes::from_static(&[0x68, 0xce, 0x0f, 0xc8])).unwrap();
    let idr = NalUnit::decode_exact(Bytes::from_static(&[
        0x65, 0x88, 0x84, 0x3a, 0x11, 0x8a, 0, 2, 0x18, 0xf1, 0xc0, 0, 0x40, 0xf6, 0x38, 0, 8,
        0x79, 0x49, 0xd7, 0x5e,
    ]))
    .unwrap();
    let avcc = AvcDecoderConfigurationRecord::try_from((
        &Sps::try_from(&sps).unwrap(),
        &Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap(),
    ))
    .unwrap();
    (
        VideoConfig::from(avcc),
        VideoFrameUnit::H264 {
            nal_units: vec![idr],
        },
    )
}

async fn get(app: &axum::Router, path: &str) -> axum::response::Response {
    app.clone()
        .oneshot(request(Method::GET, path, Body::empty()))
        .await
        .unwrap()
}

async fn playlist(response: axum::response::Response) -> MediaPlaylist {
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 32 * 1024).await.unwrap();
    let text = std::str::from_utf8(&body).unwrap();
    for tag in [
        "#EXT-X-MAP:",
        "#EXT-X-PART",
        "#EXT-X-PRELOAD-HINT",
        "#EXT-X-SERVER-CONTROL",
        "#EXT-X-INDEPENDENT-SEGMENTS",
    ] {
        assert!(!text.contains(tag), "unexpected {tag} in {text}");
    }
    let HlsPlaylist::Media(list) = hls_formats::parser::parse_playlist(text).unwrap() else {
        panic!("expected media playlist");
    };
    list
}

async fn isoff_manifest(response: axum::response::Response) -> dash_formats::mpd::Mpd {
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 32 * 1024).await.unwrap();
    dash_formats::parser::parse_mpd(std::str::from_utf8(&body).unwrap()).unwrap()
}

async fn verify_isoff(
    app: &axum::Router,
    mpd: &dash_formats::mpd::Mpd,
    with_video: bool,
    samples: &[Bytes],
    live_hub: Option<&ObservabilityHub>,
) {
    use mp4_adapter::track::MpegAudioDeclaration;
    use mp4_formats::{boxes::FileTypeBox, fourcc::FourCC, header::BoxHeader};

    assert_eq!(mpd.profiles, dash_formats::mpd::ISOFF_LIVE_PROFILE);
    assert!(mpd.service_descriptions.is_empty());
    let sets = &mpd.periods[0].adaptation_sets;
    assert_eq!(sets.len(), 1 + usize::from(with_video));
    let audio_set = sets
        .iter()
        .find(|s| s.mime_type.as_deref() == Some("audio/mp4"))
        .unwrap();
    let audio = &audio_set.representations[0];
    assert_eq!(audio.mime_type.as_deref(), Some("audio/mp4"));
    assert_eq!(audio.codecs.as_deref(), Some("mp4a.6b"));
    let base = audio.base_url.as_deref().unwrap();
    let id = base
        .strip_prefix("instances/")
        .unwrap()
        .strip_suffix('/')
        .unwrap();
    if let Some(hub) = live_hub {
        assert_eq!(mpd.mpd_type, dash_formats::types::MpdType::Dynamic);
        let window = hub
            .get_node(Some("cmaf_packager_session"), id, false)
            .unwrap();
        assert_eq!(window.snapshot["segment_format"], "dash-isoff");
    }
    let template = audio.segment_template.as_ref().unwrap();
    let segments = template.timeline.len();
    assert!((1..=3).contains(&segments));
    if live_hub.is_none() {
        assert_eq!(segments, 3);
    }
    // Only the mixed input borrows bytes at the start of the second segment.
    assert_eq!(
        audio_set.start_with_sap,
        (!with_video || segments == 1).then_some(1)
    );
    if with_video {
        let video = sets
            .iter()
            .find(|s| s.mime_type.as_deref() == Some("video/mp4"))
            .unwrap();
        assert_eq!(video.start_with_sap, Some(1));
    }
    assert!(template.availability_time_offset.is_none());
    assert_ne!(template.availability_time_complete, Some(false));
    let init = template.initialization.as_deref().unwrap();
    let media = template.media.as_ref().unwrap();
    let mut demux = Fmp4StreamDemuxEngine::new_dash(Fmp4StreamDemuxConfig::default());
    demux.select_dash_mpeg_audio(Some(MpegAudioDeclaration::Mpeg1));
    let mut frames = Vec::new();
    let assets = std::iter::once((init.to_owned(), FourCC::FTYP, FourCC::ISO5)).chain(
        (0..segments as u64).map(|i| {
            (
                media.replace("$Number$", &(template.start_number + i).to_string()),
                FourCC::STYP,
                FourCC::MSDH,
            )
        }),
    );
    for (asset, kind, brand) in assets {
        let other_profile = asset.strip_prefix("isoff_").unwrap();
        let wrong = get(app, &format!("{DASH_ROOT}{base}{other_profile}")).await;
        assert_eq!(wrong.status(), StatusCode::NOT_FOUND);
        let resp = get(app, &format!("{DASH_ROOT}{base}{asset}")).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()[header::CONTENT_TYPE], "audio/mp4");
        let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        let (header, payload) = BoxHeader::decode_prefix(bytes.clone()).unwrap();
        assert_eq!(header.box_type, kind);
        let brands =
            FileTypeBox::decode_exact(payload.slice(..header.payload_size.unwrap() as usize))
                .unwrap();
        assert_eq!(brands.major_brand, brand);
        assert!(!brands.has_compatible_brand(FourCC::CMFC));
        assert!(!brands.has_compatible_brand(FourCC::MSIX));
        demux.push_bytes(&bytes, &mut frames).unwrap();
    }
    demux.finish_eof().unwrap();
    let mut count = 0;
    for frame in frames {
        match frame {
            MediaFrame::Audio {
                frame_info,
                payload,
            } => {
                assert_eq!(payload, samples[count as usize]);
                assert_eq!(frame_info.timestamp_nano, count * 24_000_000);
                count += 1;
            }
            MediaFrame::Video { .. } => panic!("video in an audio representation"),
            _ => {}
        }
    }
    assert_eq!(count, segments as u64 * 25);
}

async fn exercise_transport(with_video: bool) {
    let (handle, center_task) = spawn_center();
    let packager = CmafPackagerManager::new(
        CmafPackagerConfig::builder()
            .segmenter(CmafSegmenterConfig {
                min_segment_duration_ns: 500_000_000,
                target_segment_duration_ns: 600_000_000,
                max_segment_duration_ns: 1_000_000_000,
                ..Default::default()
            })
            .build()
            .unwrap(),
    );
    let hub = ObservabilityHub::with_defaults();
    let app = cmaf_router(
        &handle,
        packager.clone(),
        AdmissionService::local_development(),
        hub.clone(),
    );
    let sid = StreamIdentifier::new("live".into(), "transport".into()).unwrap();
    let mut req = PublishRequest::new(PublishProtocol::RTMP, sid.clone());
    req.track_ids = StreamTrackIds {
        announced_audio_codec: Some(AudioCodecCommon::MP3),
        announced_video_codec: with_video.then_some(VideoCodecCommon::AVC),
        complete: true,
        ..Default::default()
    };
    let mut publication = handle.publish(req).await.unwrap();
    publication.ignore_control();
    let (config, video) = avc_frames();
    if with_video {
        publication
            .send(MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(config),
                layer_id: None,
            })
            .await
            .unwrap();
    }
    let audio = Mp3Config::try_new(MpegVersion::Mpeg1, 48_000, 2).unwrap();
    publication
        .send(MediaFrame::audio_config(0, AudioConfig::Mp3(audio)).unwrap())
        .await
        .unwrap();

    assert_eq!(
        get(&app, &format!("{INDEX}?_HLS_msn=0")).await.status(),
        StatusCode::BAD_REQUEST
    );
    for path in [
        format!("{ROOT}index.m3u8"),
        format!("{DASH_ROOT}manifest.mpd"),
    ] {
        let rejected = get(&app, &path).await;
        assert_eq!(rejected.status(), StatusCode::NOT_ACCEPTABLE);
        let reason: serde_json::Value =
            serde_json::from_slice(&to_bytes(rejected.into_body(), 1024).await.unwrap()).unwrap();
        assert_eq!(reason["code"], "http.segmented.unsupported_audio");
        assert_eq!(reason["profile"], "cmaf");
        assert_eq!(reason["track"], "audio");
        assert_eq!(reason["codec"], AudioCodecCommon::MP3.get_codec_name());
    }

    let first = tokio::spawn({
        let app = app.clone();
        async move { get(&app, INDEX).await }
    });
    let iso = tokio::spawn({
        let app = app.clone();
        async move { get(&app, ISOFF).await }
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while handle.describe(&sid).await.unwrap().subscribers.len() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    // 75 MPEG-1 Layer III frames at 128 kbit/s, 48 kHz = 1.8 s of silence.
    let mut mp3 = vec![0; 384];
    mp3[..4].copy_from_slice(&[0xff, 0xfb, 0x94, 0x64]);
    let mut samples = vec![Bytes::from(mp3); 75];
    if with_video {
        // MPEG-1 stereo side info, main_data_begin=1 and first part2_3_length=8.
        // The requested byte belongs to the last sample of segment zero.
        let mut previous = samples[24].to_vec();
        *previous.last_mut().unwrap() = 0xff;
        samples[24] = previous.into();
        let mut dependent = samples[25].to_vec();
        dependent[4..8].copy_from_slice(&[0, 0x80, 0, 8]);
        samples[25] = dependent.into();
    }
    for (n, sample) in samples.iter().enumerate() {
        let ts = n as u64 * 24_000_000;
        if with_video && n % 5 == 0 {
            publication
                .send(MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::AVC,
                        FrameType::KeyFrame,
                        MediaFrameTimestamp::with_timestamp_nano(ts),
                    ),
                    payload: video.clone(),
                })
                .await
                .unwrap();
        }
        publication
            .send(MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::MP3,
                    FrameType::KeyFrame,
                    SampleRate::Hz48000,
                    SampleFormat::S16,
                    ChannelLayout::Stereo,
                    ts,
                ),
                payload: sample.clone(),
            })
            .await
            .unwrap();
    }
    let live = playlist(first.await.unwrap()).await;
    let initial = isoff_manifest(iso.await.unwrap()).await;
    verify_isoff(&app, &initial, with_video, &samples, Some(&hub)).await;
    assert!(!live.end_list);
    assert!(!live.segments.is_empty());
    let prefix = live.segments[0].uri.strip_suffix("seg_0.ts").unwrap();
    assert!(prefix.starts_with("instances/"));
    let id = prefix.trim_matches('/').rsplit('/').next().unwrap();
    let window = hub
        .get_node(Some("cmaf_packager_session"), id, false)
        .unwrap();
    assert_eq!(window.snapshot["segment_format"], "mpegts");
    let instance = format!("{ROOT}{prefix}");
    // Both keys and the instance namespace must agree on the format.
    for path in [
        format!("{instance}index.m3u8"),
        format!("{instance}seg_0.m4s"),
        format!("{instance}init.mp4"),
        format!("{instance}seg_0.ts?tracks=audio"),
        format!("/dash/v1/live/transport/{prefix}seg_0.m4s"),
        format!("{DASH_ROOT}{prefix}isoff_init.mp4"),
    ] {
        assert_eq!(
            get(&app, &path).await.status(),
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }

    publication.close().await.unwrap();
    let closed = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let mpd = isoff_manifest(get(&app, ISOFF).await).await;
            if mpd.mpd_type == dash_formats::types::MpdType::Static {
                break mpd;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    verify_isoff(&app, &closed, with_video, &samples, None).await;
    let ended = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let list = playlist(get(&app, INDEX).await).await;
            if list.end_list {
                break list;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(ended.segments.len(), 3);
    assert_eq!(ended.target_duration, 1);
    let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
    let mut output = Vec::new();
    for (msn, segment) in ended.segments.iter().enumerate() {
        assert!((segment.duration - 0.6).abs() < 0.000001);
        assert_eq!(segment.uri, format!("{prefix}seg_{msn}.ts"));
        assert!(!segment.discontinuity);
        let response = get(&app, &format!("{ROOT}{}", segment.uri)).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "video/MP2T");
        let body = to_bytes(response.into_body(), 128 * 1024).await.unwrap();
        assert_eq!(body.len() % TS_PACKET_LEN, 0);
        let first = TsPacket::decode_exact(body.slice(..TS_PACKET_LEN)).unwrap();
        let second = TsPacket::decode_exact(body.slice(TS_PACKET_LEN..2 * TS_PACKET_LEN)).unwrap();
        assert_eq!(first.pid, Pid::PAT);
        assert_eq!(second.pid.get(), DEFAULT_PMT_PID);
        demux.push_bytes(&body, &mut output).unwrap();
    }
    demux.finish_eof(&mut output).unwrap();
    assert_eq!(demux.cc_discontinuities(), 0);
    assert_eq!(demux.sync_losses(), 0);
    let info = demux.stream_info().unwrap();
    assert_eq!(info.audio_codec, Some(AudioCodecCommon::MP3));
    assert_eq!(
        info.video_codec,
        with_video.then_some(VideoCodecCommon::AVC)
    );
    let mut audio_count = 0;
    let mut video_count = 0;
    for frame in output {
        match frame {
            MediaFrame::Audio {
                frame_info,
                payload,
            } => {
                assert_eq!(frame_info.timestamp_nano, audio_count * 24_000_000);
                assert_eq!(payload, samples[audio_count as usize]);
                audio_count += 1;
            }
            MediaFrame::Video { frame_info, .. } => {
                assert_eq!(frame_info.timestamp.dts(), video_count * 120_000_000);
                video_count += 1;
            }
            _ => {}
        }
    }
    assert_eq!(audio_count, 75);
    assert_eq!(video_count, if with_video { 15 } else { 0 });
    packager.shutdown_and_wait().await;
    center_task.abort();
}

#[tokio::test]
async fn protected_service_never_offers_clear_ts_or_isoff_segments() {
    use mp4_adapter::cenc::{CencKey, CencProtectionConfig};
    let (handle, center_task) = spawn_center();
    let config = CmafPackagerConfig::default()
        .with_cenc(
            CencProtectionConfig::cenc(CencKey::new([1; 16], [2; 16])),
            None,
        )
        .unwrap();
    let packager = CmafPackagerManager::new(config);
    let app = cmaf_app(&handle, &packager);
    let response = get(&app, "/rest/v1/server-info").await;
    let info: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 65_536).await.unwrap()).unwrap();
    let playback = info["http_media"]["playback"].as_array().unwrap();
    assert!(playback.iter().any(|v| v == "hls"));
    assert!(!playback.iter().any(|v| v == "hls-ts"));
    assert!(!playback.iter().any(|v| v == "dash-isoff"));
    assert_eq!(get(&app, INDEX).await.status(), StatusCode::NOT_ACCEPTABLE);
    assert_eq!(get(&app, ISOFF).await.status(), StatusCode::NOT_ACCEPTABLE);
    assert_eq!(packager.active_packager_count(), 0);
    packager.shutdown_and_wait().await;
    center_task.abort();
}

#[tokio::test]
async fn mpegts_mp3_audio_roundtrips_without_cmaf_or_ll_signaling() {
    exercise_transport(false).await;
}

#[tokio::test]
async fn mpegts_avc_mp3_roundtrips_with_continuous_transport_counters() {
    exercise_transport(true).await;
}
