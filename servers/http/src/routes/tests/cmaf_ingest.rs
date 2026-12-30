use axum::{
    body::{Body, Bytes, to_bytes},
    http::{Method, StatusCode},
};
use tokio::sync::watch;
use tower::ServiceExt;

use observability::{EventQuery, ObservabilityHub};
use server_utils::auth::{AdmissionService, PlayIntent};
use stream_center::{
    events::PublishRequest, stream_center::StreamCenter, stream_source::PublishProtocol,
};
use stream_types::StreamIdentifier;

use crate::{
    config::ServerProtocolsInfo,
    server::{HttpServer, HttpServerContext},
    sessions::cmaf_packager::CmafPackagerManager,
};

use super::{build_cmaf_vp8_aac_wire, request};

#[tokio::test(start_paused = true)]
async fn cmaf_rejects_vvc_and_av2_before_claiming_a_mixed_publication() {
    use codec_common::audio::AudioCodecCommon;
    use mp4_adapter::live::{Fmp4StreamDemuxConfig, Fmp4StreamDemuxEngine};
    use mp4_formats::{
        boxes::{
            Av2CodecConfiguration, Av2SampleEntryKind, MovieBox, SampleEntry,
            VisualSampleEntryHeader, VvcSampleEntryKind,
        },
        fourcc::FourCC,
        header::{encode_box, parse_child_boxes},
    };
    use wire_codec::{WireDecode, WireDecodeWith};

    let (handle, task) = super::spawn_center();
    let packager = CmafPackagerManager::default();
    let app = super::cmaf_app(&handle, &packager);
    // A premature attempt to claim the name would return 409 instead of 400.
    let sid = StreamIdentifier::new("live".into(), "mixed".into()).unwrap();
    let owner = handle
        .publish(PublishRequest::new(PublishProtocol::RTSP, sid))
        .await
        .unwrap();
    let boxes = parse_child_boxes(build_cmaf_vp8_aac_wire().into()).unwrap();
    let ftyp = boxes[0].encode_to_bytes().unwrap();
    let mut movie = MovieBox::decode_exact(boxes[1].payload.clone()).unwrap();
    for entry in [
        SampleEntry::Vvc {
            kind: VvcSampleEntryKind::Vvc1,
            visual: VisualSampleEntryHeader::new(320, 180),
            vvcc: Bytes::from_static(&[0, 0, 0, 0, 0xff]),
            pasp: None,
            btrt: None,
            visual_ext: Default::default(),
        },
        SampleEntry::Av2 {
            visual: VisualSampleEntryHeader::new(320, 180),
            config: Av2CodecConfiguration::decode_with_exact(
                Bytes::from_static(&[0, 0]),
                Av2SampleEntryKind::Au02,
            )
            .unwrap(),
            pixi: None,
            additional_colr: Vec::new(),
            pasp: None,
            btrt: None,
            visual_ext: Default::default(),
        },
    ] {
        movie.tracks[0].mdia.minf.stbl.stsd.entries[0] = entry;
        let init = [ftyp.clone(), encode_box(FourCC::MOOV, &movie).unwrap()].concat();
        for mut strict in [
            Fmp4StreamDemuxEngine::new_http(Default::default()),
            Fmp4StreamDemuxEngine::new_cmaf(Default::default()),
        ] {
            let mut out = Vec::new();
            assert!(matches!(
                strict.push_bytes(&init, &mut out),
                Err(mp4_adapter::errors::Mp4AdapterError::UnsupportedCodec(_))
            ));
            assert!(out.is_empty() && strict.file_info().is_none());
        }
        // Local inspection and an explicitly audio-only reader retain the AAC track.
        let mut audio_only = Fmp4StreamDemuxConfig::default();
        audio_only.demux.include_video = false;
        for mut demux in [
            Fmp4StreamDemuxEngine::new(Default::default()),
            Fmp4StreamDemuxEngine::new_http(audio_only.clone()),
            Fmp4StreamDemuxEngine::new_cmaf(audio_only),
        ] {
            demux.push_bytes(&init, &mut Vec::new()).unwrap();
            let info = demux.file_info().unwrap();
            assert_eq!(info.audio_codec, Some(AudioCodecCommon::AAC));
            assert!(info.video_codec.is_none());
        }
        let response = app
            .clone()
            .oneshot(request(
                Method::POST,
                "/cmaf/v1/live/mixed",
                Body::from(init),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    owner.close().await.unwrap();
    packager.shutdown_and_wait().await;
    task.abort();
}

#[tokio::test(start_paused = true)]
async fn cmaf_av2_validates_the_first_sample_before_claiming_the_name() {
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        video::{
            VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit,
            reader::parse_to_nal_units,
        },
    };
    use mp4_adapter::live::{Fmp4StreamMuxConfig, Fmp4StreamMuxEngine};
    use mp4_formats::{fourcc::FourCC, header::parse_child_boxes};
    use stream_center::gop::MediaFrame;

    let ivf = include_bytes!("../../../../../analyzer/inputs/tests/svt-av2.ivf");
    let payload = parse_to_nal_units(&ivf[44..286], VideoCodecCommon::AV2, None).unwrap();
    let VideoFrameUnit::Av2 { unit } = &payload else {
        panic!()
    };
    let mut mux = Fmp4StreamMuxEngine::new_cmaf(Fmp4StreamMuxConfig {
        expect_audio: false,
        ..Default::default()
    })
    .unwrap();
    mux.push_frame(&MediaFrame::VideoConfig {
        timestamp_nano: 0,
        config: Box::new(VideoConfig::from(unit.config().unwrap().clone())),
        layer_id: None,
    })
    .unwrap();
    let mut chunks = mux
        .push_frame_traced(&MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AV2,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_nano(0),
            ),
            payload,
        })
        .unwrap()
        .into_chunks();
    chunks.extend(mux.flush_traced().unwrap());
    let [init, media] = chunks.as_slice() else {
        panic!()
    };
    assert!(init.is_init && media.video_samples == 1);
    let records = parse_child_boxes(media.bytes.clone()).unwrap();
    assert_eq!(records[1].header.box_type, FourCC::MDAT);
    assert_eq!(records[1].payload.as_ref(), &ivf[68..286]);
    let mut damaged = media.bytes.to_vec();
    let sample_start = damaged.len() - records[1].payload.len();
    damaged[sample_start] = 0;

    let (handle, task) = super::spawn_center();
    let packager = CmafPackagerManager::default();
    let app = super::cmaf_app(&handle, &packager);
    let sid = StreamIdentifier::new("live".into(), "av2".into()).unwrap();
    let owner = handle
        .publish(PublishRequest::new(PublishProtocol::RTSP, sid))
        .await
        .unwrap();
    // A premature claim on the init or the moof would return 409.
    for (suffix, expected) in [
        (Bytes::new(), StatusCode::BAD_REQUEST),
        (
            records[0].encode_to_bytes().unwrap(),
            StatusCode::BAD_REQUEST,
        ),
        (Bytes::from(damaged), StatusCode::BAD_REQUEST),
        (media.bytes.clone(), StatusCode::CONFLICT),
    ] {
        let parts = vec![Ok::<_, std::io::Error>(init.bytes.clone()), Ok(suffix)];
        let body = Body::from_stream(futures::stream::iter(parts));
        let response = app
            .clone()
            .oneshot(request(Method::POST, "/cmaf/v1/live/av2", body))
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
    }
    owner.close().await.unwrap();
    packager.shutdown_and_wait().await;
    task.abort();
}

#[tokio::test(start_paused = true)]
async fn ac3_ingest_and_shared_manifests_keep_the_six_channel_layout_and_sample_clock() {
    use std::time::Duration;

    use codec_common::{
        FrameType,
        audio::{AudioCodecCommon, AudioConfig, AudioFrameInfo},
    };
    use dash_formats::mpd::Mpd;
    use hls_formats::playlist::MasterPlaylist;
    use mp4_adapter::live::{
        Fmp4StreamDemuxEngine, Fmp4StreamMuxConfig, Fmp4StreamMuxEngine, FragmentMode,
    };
    use stream_center::gop::MediaFrame;

    let sample = Bytes::from_static(include_bytes!(
        "../../../../../codec/ac3/tests/surround.ac3"
    ));
    let codec = AudioCodecCommon::AC3;
    let config = AudioConfig::from_inband_frame(codec, sample.clone()).unwrap();
    let format = config.audio_format().unwrap();
    let mut mux = Fmp4StreamMuxEngine::new_cmaf(Fmp4StreamMuxConfig {
        expect_audio: true,
        expect_video: false,
        fragment_mode: FragmentMode::EveryKeyframe,
        ..Default::default()
    })
    .unwrap();
    mux.push_frame(&MediaFrame::audio_config(0, config.clone()).unwrap())
        .unwrap();
    for i in 0..12 {
        let frame = MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                codec,
                FrameType::KeyFrame,
                format.sample_rate,
                format.sample_format,
                format.channels,
                i * 32_000_000,
            ),
            payload: sample.clone(),
        };
        assert!(mux.push_frame(&frame).unwrap().is_none());
    }
    let wire = mux.flush().unwrap().unwrap();

    let (handle, center_task) = super::spawn_center();
    let packager = CmafPackagerManager::default();
    let app = super::cmaf_app(&handle, &packager);
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(1);
    let body = Body::from_stream(futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    }));
    let ingest = tokio::spawn(app.clone().oneshot(request(
        Method::POST,
        "/cmaf/v1/live/ac3",
        body,
    )));
    tx.send(Ok(wire)).await.unwrap();
    let sid = StreamIdentifier::new("live".into(), "ac3".into()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while handle.describe(&sid).await.is_err() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();

    async fn get(app: &axum::Router, uri: &str) -> Bytes {
        let response = app
            .clone()
            .oneshot(request(Method::GET, uri, Body::empty()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{uri}");
        to_bytes(response.into_body(), 1024 * 1024).await.unwrap()
    }
    let hls = get(&app, "/hls/v1/live/ac3/master.m3u8").await;
    let master = MasterPlaylist::parse(std::str::from_utf8(&hls).unwrap()).unwrap();
    let [variant] = master.variants.as_slice() else {
        panic!("expected one variant")
    };
    let [audio] = master.media.as_slice() else {
        panic!("expected one rendition")
    };
    assert_eq!(variant.codecs.as_deref(), Some("ac-3"));
    assert_eq!(variant.audio.as_ref(), Some(&audio.group_id));
    assert_eq!(audio.channels.as_deref(), Some("6"));
    assert!(audio.uri.is_none());
    let xml = get(&app, "/dash/v1/live/ac3/manifest.mpd").await;
    let mpd = Mpd::parse(std::str::from_utf8(&xml).unwrap()).unwrap();
    let rep = &mpd.periods[0].adaptation_sets[0].representations[0];
    assert_eq!(rep.codecs.as_deref(), Some("ac-3"));
    assert_eq!(
        rep.audio_sampling_rate,
        Some(dash_formats::types::AudioSamplingRate::Single(48_000))
    );
    let channels = &rep.audio_channel_configurations[0];
    assert_eq!(
        channels.scheme_id_uri,
        "tag:dolby.com,2014:dash:audio_channel_configuration:2011"
    );
    assert_eq!(channels.value.as_deref(), Some("F801"));
    let base = rep.base_url.as_deref().unwrap();
    assert_eq!(variant.uri, format!("{base}index.m3u8"));
    let direct = app
        .clone()
        .oneshot(request(Method::GET, "/fmp4/v1/live/ac3.mp4", Body::empty()))
        .await
        .unwrap();
    assert_eq!(direct.status(), StatusCode::OK);
    drop(tx);
    assert_eq!(ingest.await.unwrap().unwrap().status(), StatusCode::OK);
    let direct = to_bytes(direct.into_body(), 1024 * 1024).await.unwrap();
    let init = get(&app, &format!("/hls/v1/live/ac3/{base}init.mp4")).await;
    let seg = get(&app, &format!("/dash/v1/live/ac3/{base}seg_0.m4s")).await;
    for (mut demux, bytes) in [
        (
            Fmp4StreamDemuxEngine::new(Default::default()),
            direct.to_vec(),
        ),
        (
            Fmp4StreamDemuxEngine::new_cmaf(Default::default()),
            [init, seg].concat(),
        ),
    ] {
        let mut frames = Vec::new();
        demux.push_bytes(&bytes, &mut frames).unwrap();
        demux.finish_eof().unwrap();
        let mut audio = frames.iter().filter(|f| f.is_audio());
        assert!(
            matches!(audio.next(), Some(MediaFrame::AudioConfig { config: c, audio_format, .. })
            if c.same_decoder_config(&config) && *audio_format == format)
        );
        for i in 0..12 {
            let Some(MediaFrame::Audio {
                frame_info,
                payload,
            }) = audio.next()
            else {
                panic!("missing AC-3 sample {i}");
            };
            assert_eq!(frame_info.timestamp_nano, i * 32_000_000);
            assert_eq!(frame_info.format, format);
            assert_eq!(payload, &sample);
        }
        assert!(audio.next().is_none());
    }
    packager.shutdown_and_wait().await;
    center_task.abort();
}

#[tokio::test]
async fn httpfmp4_and_cmaf_ingest_auth_methods_and_conflict() {
    let mut center = StreamCenter::new();
    let handle = center.handle();
    let center_task = tokio::spawn(async move { center.run().await.unwrap() });

    // 1. Public playback allows /fmp4/v1/... and denies /cmaf/v1/... before body read.
    let public_auth = AdmissionService::public_playback(vec![PlayIntent {
        stream: StreamIdentifier::new("live".into(), "pubok".into()).unwrap(),
        options: Default::default(),
    }])
    .unwrap();
    let app = HttpServer::build_router(HttpServerContext {
        protocols_info: watch::channel(ServerProtocolsInfo::from_http_port(0)).1,
        moq_cert_hashes_getter: None,
        relays: None,
        node: None,
        playback: Default::default(),
        stream_center: handle.clone(),
        signaling: None,
        observability: ObservabilityHub::noop(),
        auth: public_auth,
        client_ice_servers: Vec::new(),
        cmaf_packager: Default::default(),
        vod_archive: None,
        httpfmp4_config: Default::default(),
        httpflv_chunk_size: crate::sessions::httpflv::session::DEFAULT_HTTPFLV_CHUNK_SIZE,
    });
    let denied_push = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/cmaf/v1/live/pubok",
            Body::from("not-even-read"),
        ))
        .await
        .unwrap();
    assert_eq!(denied_push.status(), StatusCode::FORBIDDEN);

    let missing_pull = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/fmp4/v1/live/pubok.mp4",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(missing_pull.status(), StatusCode::NOT_FOUND);

    // 2. Local development auth checks HEAD rejection (405), malformed init (400), and DuplicateStream (409).
    let dev_app = HttpServer::build_router(HttpServerContext {
        protocols_info: watch::channel(ServerProtocolsInfo::from_http_port(0)).1,
        moq_cert_hashes_getter: None,
        relays: None,
        node: None,
        playback: Default::default(),
        stream_center: handle.clone(),
        signaling: None,
        observability: ObservabilityHub::noop(),
        auth: AdmissionService::local_development(),
        client_ice_servers: Vec::new(),
        cmaf_packager: Default::default(),
        vod_archive: None,
        httpfmp4_config: Default::default(),
        httpflv_chunk_size: crate::sessions::httpflv::session::DEFAULT_HTTPFLV_CHUNK_SIZE,
    });
    assert_eq!(
        dev_app
            .clone()
            .oneshot(request(
                Method::HEAD,
                "/fmp4/v1/live/test.mp4",
                Body::empty()
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
    assert_eq!(
        dev_app
            .clone()
            .oneshot(request(Method::HEAD, "/cmaf/v1/live/test", Body::empty()))
            .await
            .unwrap()
            .status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
    assert_eq!(
        dev_app
            .clone()
            .oneshot(request(
                Method::POST,
                "/cmaf/v1/live/bad",
                Body::from(&b"\x00\x00\x00\x08moof"[..]),
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );

    let id = StreamIdentifier::new("live".into(), "busy".into()).unwrap();
    let _active_pub = handle
        .publish(PublishRequest::new(PublishProtocol::RTMP, id))
        .await
        .unwrap();
    let wire = build_cmaf_vp8_aac_wire();
    let conflict = dev_app
        .oneshot(request(
            Method::POST,
            "/cmaf/v1/live/busy",
            Body::from(wire),
        ))
        .await
        .unwrap();
    assert_eq!(conflict.status(), StatusCode::CONFLICT);
    center_task.abort();
}

#[tokio::test]
async fn cmaf_ingest_rejects_reinit_moov_and_observability_respects_noop_and_domains() {
    let mut center = StreamCenter::new();
    let handle = center.handle();
    let center_task = tokio::spawn(async move { center.run().await.unwrap() });
    let hub = ObservabilityHub::with_defaults();
    let packager = CmafPackagerManager::default();
    let app = HttpServer::build_router(HttpServerContext {
        protocols_info: watch::channel(ServerProtocolsInfo::from_http_port(0)).1,
        moq_cert_hashes_getter: None,
        relays: None,
        node: None,
        playback: Default::default(),
        stream_center: handle.clone(),
        signaling: None,
        observability: hub.clone(),
        auth: AdmissionService::local_development(),
        client_ice_servers: Vec::new(),
        cmaf_packager: packager.clone(),
        vod_archive: None,
        httpfmp4_config: Default::default(),
        httpflv_chunk_size: crate::sessions::httpflv::session::DEFAULT_HTTPFLV_CHUNK_SIZE,
    });

    // 1. Concatenating two full fMP4 streams (second `moov` mid-stream) must fail with 400 Bad Request!
    let wire = build_cmaf_vp8_aac_wire();
    let mut double_moov = wire.clone();
    double_moov.extend_from_slice(&wire);
    let reinit_resp = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/cmaf/v1/live/reinit_moov",
            Body::from(double_moov),
        ))
        .await
        .unwrap();
    assert_eq!(reinit_resp.status(), StatusCode::BAD_REQUEST);

    // 2. Failed HTTP-fMP4 404 handshake closes its observability node with an explicit reason (never "dropped").
    let miss_fmp4 = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/fmp4/v1/live/does_not_exist.mp4",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(miss_fmp4.status(), StatusCode::NOT_FOUND);

    // 3. CMAF packager connected and disconnected events share the `"cmaf_packager"` domain.
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
    let body = Body::from_stream(futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    }));
    let ingest_task = tokio::spawn({
        let app = app.clone();
        async move {
            app.oneshot(request(Method::POST, "/cmaf/v1/live/obs_dom", body))
                .await
                .unwrap()
        }
    });
    tx.send(Ok(Bytes::from(wire))).await.unwrap();
    let sid = StreamIdentifier::new("live".into(), "obs_dom".into()).unwrap();
    for _ in 0..50 {
        if handle.describe(&sid).await.is_ok() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let master_resp = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/hls/v1/live/obs_dom/master.m3u8",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(master_resp.status(), StatusCode::OK);
    let master_text = String::from_utf8(
        to_bytes(master_resp.into_body(), 32 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let hls_formats::playlist::HlsPlaylist::Master(master) =
        hls_formats::parser::parse_playlist(&master_text).unwrap()
    else {
        panic!("expected master playlist");
    };
    let inst_prefix = master.variants[0]
        .uri
        .strip_suffix("index.m3u8")
        .expect("expected instances/{id}/index.m3u8 variant URI");
    let hls_ok = app
        .clone()
        .oneshot(request(
            Method::GET,
            &format!("/hls/v1/live/obs_dom/{inst_prefix}init.mp4"),
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(hls_ok.status(), StatusCode::OK);
    let init = to_bytes(hls_ok.into_body(), 64 * 1024).await.unwrap();
    assert!(!init.is_empty());
    drop(tx);
    assert_eq!(ingest_task.await.unwrap().status(), StatusCode::OK);
    packager.shutdown_and_wait().await;

    let events = hub.read_events(&EventQuery::default()).events;
    let connected = events
        .iter()
        .find(|e| e.kind == "cmaf_packager.connected")
        .expect("expected cmaf_packager.connected event");
    let disconnected = events
        .iter()
        .find(|e| e.kind == "cmaf_packager.disconnected")
        .expect("expected cmaf_packager.disconnected event");
    assert_eq!(connected.domain, "cmaf_packager");
    assert_eq!(disconnected.domain, "cmaf_packager");

    let closed_nodes = hub.list_nodes(Some("httpfmp4_session"), true);
    assert!(
        closed_nodes
            .iter()
            .all(|n| !format!("{:?}", n.lifecycle).contains("dropped")),
        "failed HTTP-fMP4 handshakes must not archive `dropped` close_reason: {closed_nodes:?}"
    );

    center_task.abort();
}

#[tokio::test(start_paused = true)]
async fn stalled_center_times_out_cmaf_publish_with_503_and_respects_shorter_grant() {
    use axum::response::IntoResponse;
    use server_utils::auth::{AuthCredential, AuthProtocol, PublishIntent, RequestMeta, authorize};
    use std::{sync::Arc, time::Duration};
    use yams_diagnostics::find_source;

    use crate::sessions::cmaf::{errors::CmafIngestSessionError, session::CmafIngestSession};

    #[derive(Debug)]
    struct ExpiringGrant(Duration);
    impl server_utils::auth::Authenticator for ExpiringGrant {
        fn authenticate<'a>(
            &'a self,
            _: &'a server_utils::auth::AuthRequest<'_>,
        ) -> server_utils::auth::AuthFuture<'a> {
            let ttl = self.0;
            Box::pin(async move {
                Ok(server_utils::auth::Identity {
                    subject: server_utils::auth::Subject::Authenticated {
                        issuer: "test".into(),
                        id: "u".into(),
                    },
                    expires_at: Some(tokio::time::Instant::now() + ttl),
                })
            })
        }
    }
    impl server_utils::auth::AccessPolicy for ExpiringGrant {
        fn evaluate(
            &self,
            _: server_utils::auth::PolicyInput<'_>,
        ) -> Result<server_utils::auth::Decision, server_utils::auth::AuthError> {
            Ok(server_utils::auth::Decision::Allow(Default::default()))
        }
    }

    let _center = StreamCenter::new();
    let id = StreamIdentifier::new("live".into(), "stalled_ingest".into()).unwrap();
    let wire = build_cmaf_vp8_aac_wire();
    let auth = authorize(
        &AdmissionService::local_development(),
        RequestMeta::new(
            AuthProtocol::CmafIngest,
            Some("127.0.0.1:1234".parse().unwrap()),
            None,
        ),
        PublishIntent { stream: id.clone() },
        &AuthCredential::None,
    )
    .await
    .unwrap();

    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);

    let err = CmafIngestSession::new(_center.handle(), auth)
        .run(Body::from(wire.clone()))
        .await
        .unwrap_err();
    assert!(matches!(err, CmafIngestSessionError::ControlTimeout(_)));
    assert!(find_source::<tokio::time::error::Elapsed>(&err).is_some());
    let http = crate::errors::HttpServerError::from(err);
    assert_eq!(http.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(http.reason().code(), "cmaf.publish_timeout");
    assert_eq!(
        http.into_response().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let output = logs.contents();
    assert_eq!(output.lines().count(), 1, "{output}");
    assert!(
        output.contains("WARN") && output.contains("cmaf.publish_timeout"),
        "{output}"
    );

    let short_auth = AdmissionService::new(
        Arc::new(ExpiringGrant(Duration::from_secs(1))),
        Arc::new(ExpiringGrant(Duration::from_secs(1))),
    );
    let auth = authorize(
        &short_auth,
        RequestMeta::new(AuthProtocol::CmafIngest, None, None),
        PublishIntent { stream: id },
        &AuthCredential::None,
    )
    .await
    .unwrap();
    let err = CmafIngestSession::new(_center.handle(), auth)
        .run(Body::from(wire))
        .await
        .unwrap_err();
    assert!(matches!(err, CmafIngestSessionError::Forbidden));
}
