//! End-to-end tests for Issue #396:
//! 1. CENC (`cenc` / `cbcs`) HLS & DASH packaging, client fail-fast / decryption, Analyzer inspection, and redaction.
//! 2. WebVTT / IMSC1 subtitle tracks + SCTE-35 (`EXT-X-DATERANGE`, DASH `EventStream`, and in-band `emsg`).
//! 3. Live-to-VOD archive (`ftyp+moov+sidx+moof+mdat+mfra`), HTTP `HEAD`/`GET`/`Range` `206`/`416`, auth-before-disk, and HLS/DASH byte-range playback.

use std::{num::NonZeroU64, sync::Arc, time::Duration};

use analyzer_inputs::{EntityAnchor, inspect_lineage_node};
use client_utils::{
    http::{
        HttpClientConnection, HttpEndpoint, HttpMethod, HttpRequest, native::NativeHttp1Backend,
    },
    sink::{SessionOptions, frame_channel},
    tap::NoopTap,
};
use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{
        AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate,
    },
    video::{VideoCodecCommon, VideoFrameInfo, VideoFrameUnit},
};
use dash_client::client::{DashClient, DashClientConfig};
use futures::StreamExt;
use hls_client::client::{HlsClient, HlsClientConfig};
use http_server::{
    server::HttpServer,
    sessions::{cmaf_packager::CmafPackagerConfig, vod::VodArchiveConfig},
};
use media_core::{
    MediaFrame, StreamMetadata, SubtitleFormat, TimedStreamEvent, TimedSubtitleSample,
};
use mp4_adapter::{
    cenc::{CencKey, CencKeyRing, CencProtectionConfig},
    cmaf::CmafSegmenterConfig,
};
use mp4_formats::header::BoxHeader;
use scte35_formats::{SpliceCommand, SpliceInfoSection, SpliceInsert};
use server_utils::auth::{
    AccessPolicy, AdmissionService, Approval, AuthCredential, AuthError, AuthFuture, AuthRequest,
    Authenticator, Decision, Identity, PolicyInput,
};
use stream_center::{
    events::PublishRequest,
    stream_center::{StreamCenter, StreamCenterHandle},
    stream_source::PublishProtocol,
};
use stream_types::StreamIdentifier;
use tokio::{net::TcpListener, task::JoinHandle};
use tokio_util::{bytes::Bytes, sync::CancellationToken};
use url::Url;
use wire_codec::WireDecode;

const TEST_KEY_BYTES: [u8; 16] = [
    0xA5, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF,
];
const TEST_KEY_HEX: &str = "a5112233445566778899aabbccddeeff";
const TEST_KID: [u8; 16] = [
    0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x80, 0x90, 0xA0, 0xB0, 0xC0, 0xD0, 0xE0, 0xF0, 0x01,
];
const TEST_TOKEN: &str = "vod-secret-token";

struct TestHttpEnv {
    port: u16,
    center: StreamCenterHandle,
    shutdown: CancellationToken,
    server_task: JoinHandle<()>,
    center_task: JoinHandle<()>,
}

impl TestHttpEnv {
    async fn start(
        packager_cfg: CmafPackagerConfig,
        vod_cfg: Option<VodArchiveConfig>,
        auth: AdmissionService,
    ) -> Self {
        let mut center = StreamCenter::new();
        let handle = center.handle();
        let center_task = tokio::spawn(async move { center.run().await.unwrap() });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut server = HttpServer::try_new(listener, handle.clone(), None, auth)
            .unwrap()
            .with_cmaf_packager_config(packager_cfg);
        if let Some(vod) = vod_cfg {
            server = server.with_vod_archive(vod).unwrap();
        }
        let shutdown = CancellationToken::new();
        let server_shutdown = shutdown.clone();
        let server_task = tokio::spawn(async move {
            let _ = server.run_until(server_shutdown).await;
        });
        Self {
            port,
            center: handle,
            shutdown,
            server_task,
            center_task,
        }
    }

    async fn stop(self) {
        self.shutdown.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), self.server_task)
            .await
            .expect("server shutdown timed out");
        drop(self.center);
        self.center_task.abort();
        let _ = self.center_task.await;
    }
}

async fn raw_http(
    port: u16,
    method: HttpMethod,
    target: &str,
    extra_headers: &[(&str, &str)],
) -> (u16, Vec<(String, String)>, Bytes) {
    let endpoint = HttpEndpoint {
        is_tls: false,
        host: "127.0.0.1".to_owned(),
        port,
        host_header: format!("127.0.0.1:{port}"),
        path_and_query: target.to_owned(),
    };
    let limit = Duration::from_secs(5);
    let mut conn = <NativeHttp1Backend as client_utils::http::HttpClientBackend>::connect(
        &endpoint,
        &Default::default(),
        limit,
        Arc::new(std::sync::Mutex::new(NoopTap)),
    )
    .await
    .unwrap();
    let mut req = HttpRequest::new(method, target)
        .with_header("Host", endpoint.host_header)
        .with_header("Connection", "close");
    for &(k, v) in extra_headers {
        req = req.with_header(k, v);
    }
    let head = conn.send_request(req).await.unwrap();
    let body = if method == HttpMethod::Head {
        Bytes::new()
    } else {
        conn.collect_body(8 * 1024 * 1024).await.unwrap()
    };
    (head.status, head.headers, body)
}

fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn packager_config_with(
    cenc: Option<CencProtectionConfig>,
    key_uri: Option<String>,
) -> CmafPackagerConfig {
    let seg = CmafSegmenterConfig {
        target_segment_duration_ns: 1_000_000_000,
        min_segment_duration_ns: 200_000_000,
        part_target_duration_ns: 250_000_000,
        ..Default::default()
    };
    let mut cfg = CmafPackagerConfig::try_new(
        8,
        16,
        Duration::from_secs(10),
        Duration::from_secs(10),
        Duration::from_secs(5),
        Duration::from_secs(5),
        seg,
    )
    .unwrap();
    if let Some(cenc) = cenc {
        cfg = cfg.with_cenc(cenc, key_uri).unwrap();
    }
    cfg
}

fn sample_video_and_audio(ts_ms: u64, fill: u8) -> (MediaFrame, MediaFrame) {
    // Valid H.264 High IDR slice header prefix (matching codec/h264/src/picture.rs) + payload bytes.
    let mut idr_bytes = Vec::with_capacity(64);
    idr_bytes.extend_from_slice(&[0x65, 0x88, 0x84, 0x00, 0xCF, 0xCC]);
    idr_bytes.extend(std::iter::repeat_n(fill, 58));
    let idr = codec_h264::nalu::NalUnit::decode_exact(Bytes::from(idr_bytes)).unwrap();
    let video = MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::AVC,
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_nano(ts_ms * 1_000_000),
        ),
        payload: VideoFrameUnit::H264 {
            nal_units: vec![idr],
        },
    };
    let audio = MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::AAC,
            FrameType::CodedFrames,
            SampleRate::from_hz(48_000),
            SampleFormat::S16,
            ChannelLayout::Stereo,
            ts_ms * 1_000_000,
        ),
        payload: Bytes::from(vec![fill; 32]),
    };
    (video, audio)
}

fn sample_configs() -> (MediaFrame, MediaFrame) {
    // Real libx264 High profile 128x96 H.264 avcC (matching codec/h264/src/picture.rs fixture).
    let sps: &[u8] = &[
        0x67, 0x64, 0x00, 0x0A, 0xAC, 0xD3, 0x08, 0x36, 0xC0, 0x44, 0x00, 0x00, 0x03, 0x00, 0x04,
        0x00, 0x00, 0x03, 0x00, 0xC8, 0x3C, 0x48, 0x94, 0xE0,
    ];
    let pps: &[u8] = &[0x68, 0xEA, 0xA3, 0xCB, 0x22, 0xC0];
    let mut raw_avcc = Vec::new();
    raw_avcc.extend_from_slice(&[0x01, sps[1], sps[2], sps[3], 0xFF, 0xE1]);
    raw_avcc.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    raw_avcc.extend_from_slice(sps);
    raw_avcc.push(0x01);
    raw_avcc.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    raw_avcc.extend_from_slice(pps);
    let avcc =
        codec_h264::avc_decoder_configuration_record::AvcDecoderConfigurationRecord::decode_exact(
            Bytes::from(raw_avcc),
        )
        .unwrap();
    let v = MediaFrame::VideoConfig {
        timestamp_nano: 0,
        config: Box::new(codec_common::video::VideoConfig::from(avcc)),
        layer_id: None,
    };
    let asc = AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap();
    let a = MediaFrame::audio_config(0, AudioConfig::from(asc)).unwrap();
    (v, a)
}

fn sample_scte35(event_id: u32) -> Bytes {
    SpliceInfoSection::new(
        0,
        SpliceCommand::SpliceInsert(SpliceInsert {
            splice_event_id: event_id,
            splice_event_cancel_indicator: false,
            out_of_network_indicator: true,
            program_splice_flag: true,
            duration_flag: false,
            splice_immediate_flag: true,
            splice_time: None,
            components: Vec::new(),
            break_duration: None,
            unique_program_id: 1,
            avail_num: 1,
            avails_expected: 1,
        }),
    )
    .encode_to_bytes()
    .unwrap()
}

async fn wait_for_200(port: u16, path: &str) -> Bytes {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (status, _, body) = raw_http(port, HttpMethod::Get, path, &[]).await;
            if status == 200 {
                return body;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for 200 on {path}"))
}

fn parse_box_types(data: &[u8]) -> Vec<[u8; 4]> {
    let mut out = Vec::new();
    let mut slice = Bytes::copy_from_slice(data);
    while !slice.is_empty() {
        let Ok((hdr, rest)) = BoxHeader::decode_prefix(slice.clone()) else {
            break;
        };
        out.push(*hdr.box_type.as_bytes());
        let len = match hdr.payload_size {
            Some(sz) if sz as usize <= rest.len() => sz as usize,
            _ => break,
        };
        slice = rest.slice(len..);
    }
    out
}

#[derive(Debug)]
struct TokenAuth;

impl Authenticator for TokenAuth {
    fn authenticate<'a>(&'a self, req: &'a AuthRequest<'_>) -> AuthFuture<'a> {
        let ok = match req.credential {
            AuthCredential::Bearer(t) | AuthCredential::QueryToken(t) => t == TEST_TOKEN,
            _ => false,
        };
        Box::pin(async move {
            if ok {
                Ok(Identity::authenticated("test", "viewer"))
            } else {
                Err(AuthError::unauthorized("invalid token"))
            }
        })
    }
}

#[derive(Debug)]
struct AllowAll;

impl AccessPolicy for AllowAll {
    fn evaluate(&self, _: PolicyInput<'_>) -> Result<Decision, AuthError> {
        Ok(Decision::Allow(Approval::default()))
    }
}

#[tokio::test]
async fn cenc_and_cbcs_hls_dash_encryption_decryption_analyzer_and_redaction_e2e() {
    let key = CencKey::new(TEST_KID, TEST_KEY_BYTES);
    let ring = CencKeyRing::new().with_key(key.clone());

    for (label, prot, hls_method, dash_scheme) in [
        (
            "cenc",
            CencProtectionConfig::cenc(key.clone()),
            "SAMPLE-AES-CTR",
            "cenc",
        ),
        (
            "cbcs",
            CencProtectionConfig::cbcs(key.clone(), [0x5A; 16]),
            "SAMPLE-AES",
            "cbcs",
        ),
    ] {
        let hls_cfg = HlsClientConfig {
            cenc_keys: ring.clone(),
            session: SessionOptions::ordered(),
            low_latency: false,
            ..Default::default()
        };
        let dash_cfg = DashClientConfig {
            cenc_keys: ring.clone(),
            session: SessionOptions::ordered(),
            low_latency: false,
            ..Default::default()
        };
        for dbg in [
            format!("{key:?}"),
            format!("{ring:?}"),
            format!("{hls_cfg:?}"),
            format!("{dash_cfg:?}"),
        ] {
            assert!(!dbg.contains(TEST_KEY_HEX), "leaked key in Debug: {dbg}");
        }

        let env = TestHttpEnv::start(
            packager_config_with(Some(prot), Some(format!("skd://{label}-key"))),
            None,
            AdmissionService::local_development(),
        )
        .await;
        let sid = StreamIdentifier::new("live".into(), format!("enc_{label}")).unwrap();
        let mut pub_h = env
            .center
            .publish(PublishRequest::new(PublishProtocol::RTMP, sid))
            .await
            .unwrap();
        pub_h.ignore_control();
        let (vc, ac) = sample_configs();
        pub_h.send(vc).await.unwrap();
        pub_h.send(ac).await.unwrap();

        let hls_master_path = format!("/hls/v1/live/enc_{label}/master.m3u8");
        let hls_media_path = format!("/hls/v1/live/enc_{label}/index.m3u8");
        let dash_path = format!("/dash/v1/live/enc_{label}/manifest.mpd");

        // Warm up the packager right after configs so it subscribes before GOPs publish.
        let warm_path = hls_media_path.clone();
        let warm_port = env.port;
        let warm = tokio::spawn(async move { wait_for_200(warm_port, &warm_path).await });
        tokio::time::sleep(Duration::from_millis(30)).await;

        // Publish two keyframe segments so packager emits init + complete fragments.
        for (ts_ms, fill) in [(0u64, 0x11u8), (500, 0x22), (1_000, 0x33), (1_500, 0x44)] {
            let (v, a) = sample_video_and_audio(ts_ms, fill);
            pub_h.send(v).await.unwrap();
            pub_h.send(a).await.unwrap();
        }
        let media_body = warm.await.unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        pub_h.close().await.unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;

        let master_body = wait_for_200(env.port, &hls_master_path).await;
        let master_text = std::str::from_utf8(&master_body).unwrap();
        let master = hls_formats::playlist::MasterPlaylist::parse(master_text).unwrap();
        assert!(
            master
                .session_keys
                .iter()
                .any(|k| k.method.as_str() == hls_method),
            "expected {hls_method} in HLS master: {master_text}"
        );
        let media_text = std::str::from_utf8(&media_body).unwrap();
        let media = hls_formats::playlist::MediaPlaylist::parse(media_text).unwrap();
        assert!(!media.segments.is_empty());
        assert!(
            media
                .segments
                .iter()
                .flat_map(|s| s.keys.iter())
                .any(|k| k.method.as_str() == hls_method),
            "expected {hls_method} in HLS media playlist: {media_text}"
        );

        let mpd_body = wait_for_200(env.port, &dash_path).await;
        let mpd_text = std::str::from_utf8(&mpd_body).unwrap();
        let mpd = dash_formats::parser::parse_mpd(mpd_text).unwrap();
        assert!(mpd_text.contains("cenc:default_KID="), "{mpd_text}");
        assert!(mpd_text.contains("cenc:pssh"), "{mpd_text}");
        assert!(
            mpd.periods[0].adaptation_sets[0]
                .content_protections
                .iter()
                .any(|cp| cp.value.as_deref() == Some(dash_scheme)),
            "expected {dash_scheme} ContentProtection: {mpd_text}"
        );

        // Fail fast without keys.
        let hls_url =
            Url::parse(&format!("http://127.0.0.1:{}{hls_master_path}", env.port)).unwrap();
        let dash_url = Url::parse(&format!("http://127.0.0.1:{}{dash_path}", env.port)).unwrap();
        let (mut sink, _rx) = frame_channel(16);
        let err = HlsClient::<NativeHttp1Backend>::new(HlsClientConfig {
            session: SessionOptions::ordered(),
            low_latency: false,
            ..Default::default()
        })
        .pull_into_sink(&hls_url, &mut sink)
        .await
        .unwrap_err();
        assert!(
            matches!(
                err,
                hls_client::errors::HlsClientError::EncryptedStream { .. }
            ),
            "expected HlsClientError::EncryptedStream, got {err:?}"
        );

        let (mut sink, _rx) = frame_channel(16);
        let err = DashClient::<NativeHttp1Backend>::new(DashClientConfig {
            session: SessionOptions::ordered(),
            low_latency: false,
            ..Default::default()
        })
        .pull_into_sink(&dash_url, &mut sink)
        .await
        .unwrap_err();
        assert!(
            matches!(err, dash_client::errors::DashClientError::EncryptedStream),
            "expected DashClientError::EncryptedStream, got {err:?}"
        );

        // Decrypt cleanly via HlsClient and DashClient.
        let (mut hls_sink, mut hls_rx) = frame_channel(64);
        let hls_task = tokio::spawn(async move {
            HlsClient::<NativeHttp1Backend>::new(hls_cfg)
                .pull_into_sink(&hls_url, &mut hls_sink)
                .await
                .unwrap()
        });
        let mut hls_v_fills = Vec::new();
        let mut hls_a_fills = Vec::new();
        while let Some(item) = hls_rx.next().await {
            match item.frame {
                MediaFrame::Video {
                    payload: VideoFrameUnit::H264 { nal_units },
                    ..
                } => hls_v_fills.push(*nal_units[0].body.last().unwrap()),
                MediaFrame::Audio { payload, .. } => hls_a_fills.push(payload[0]),
                _ => {}
            }
        }
        hls_task.await.unwrap();
        assert_eq!(
            hls_v_fills,
            vec![0x11, 0x22, 0x33, 0x44],
            "{label} HLS video"
        );
        assert_eq!(
            hls_a_fills,
            vec![0x11, 0x22, 0x33, 0x44],
            "{label} HLS audio"
        );

        let (mut dash_sink, mut dash_rx) = frame_channel(64);
        let dash_task = tokio::spawn(async move {
            DashClient::<NativeHttp1Backend>::new(dash_cfg)
                .pull_into_sink(&dash_url, &mut dash_sink)
                .await
                .unwrap()
        });
        let mut dash_v_fills = Vec::new();
        let mut dash_a_fills = Vec::new();
        while let Some(item) = dash_rx.next().await {
            match item.frame {
                MediaFrame::Video {
                    payload: VideoFrameUnit::H264 { nal_units },
                    ..
                } => dash_v_fills.push(*nal_units[0].body.last().unwrap()),
                MediaFrame::Audio { payload, .. } => dash_a_fills.push(payload[0]),
                _ => {}
            }
        }
        dash_task.await.unwrap();
        assert_eq!(
            dash_v_fills,
            vec![0x11, 0x22, 0x33, 0x44],
            "{label} DASH video"
        );
        assert_eq!(
            dash_a_fills,
            vec![0x11, 0x22, 0x33, 0x44],
            "{label} DASH audio"
        );

        // Inspect encrypted init + media segment with Analyzer (zero false NALU errors).
        let init_uri = media
            .init_map
            .as_ref()
            .or_else(|| media.segments.iter().find_map(|s| s.init_map.as_ref()))
            .expect("expected EXT-X-MAP")
            .uri
            .clone();
        let init_path = format!("/hls/v1/live/enc_{label}/{init_uri}");
        let init_bytes = wait_for_200(env.port, &init_path).await;
        let seg_uri = &media.segments[0].uri;
        let seg_path = format!("/hls/v1/live/enc_{label}/{seg_uri}");
        let seg_bytes = wait_for_200(env.port, &seg_path).await;
        let combined = [init_bytes.as_ref(), seg_bytes.as_ref()].concat();
        let session =
            analyzer_inputs::Inputs::from_bytes("enc.mp4", Bytes::from(combined), None).unwrap();
        assert!(!session.frames.is_empty());
        assert!(
            session.frames.iter().all(|f| !f.is_corrupted),
            "{label}: false corruption diagnostic on encrypted sample"
        );
        let first_sample = &session.frames[0];
        let sample_stack = session.resolve_lineage(EntityAnchor::Frame(first_sample.id));
        let sample_view =
            inspect_lineage_node(&session, sample_stack.active_node().unwrap()).unwrap();
        assert_eq!(sample_view.error_message, None);
        assert!(
            sample_view
                .tree
                .nodes
                .iter()
                .any(|n| n.name() == "cenc_sample_layout")
        );

        env.stop().await;
    }
}

#[tokio::test]
async fn subtitles_webvtt_imsc1_and_scte35_daterange_eventstream_emsg_e2e() {
    let env = TestHttpEnv::start(
        packager_config_with(None, None),
        None,
        AdmissionService::local_development(),
    )
    .await;
    let sid = StreamIdentifier::new("live".into(), "subs_scte".into()).unwrap();
    let mut pub_h = env
        .center
        .publish(PublishRequest::new(PublishProtocol::RTMP, sid))
        .await
        .unwrap();
    pub_h.ignore_control();
    let (vc, ac) = sample_configs();
    pub_h.send(vc).await.unwrap();
    pub_h.send(ac).await.unwrap();

    let warm_port = env.port;
    let warm =
        tokio::spawn(
            async move { wait_for_200(warm_port, "/hls/v1/live/subs_scte/index.m3u8").await },
        );
    tokio::time::sleep(Duration::from_millis(30)).await;

    let scte_payload = sample_scte35(77);
    let (v0, a0) = sample_video_and_audio(0, 0x10);
    pub_h.send(v0).await.unwrap();
    pub_h.send(a0).await.unwrap();
    pub_h
        .send(MediaFrame::Metadata {
            timestamp_nano: 200_000_000,
            metadata: Box::new(StreamMetadata {
                subtitle: Some(TimedSubtitleSample {
                    format: SubtitleFormat::WebVtt,
                    duration_ns: 600_000_000,
                    cue_id: Some("cue-1".to_owned()),
                    settings: None,
                    language: Some("eng".to_owned()),
                    payload: Bytes::from_static(b"Hello subtitles"),
                }),
                ..Default::default()
            }),
        })
        .await
        .unwrap();
    pub_h
        .send(MediaFrame::Metadata {
            timestamp_nano: 500_000_000,
            metadata: Box::new(StreamMetadata {
                timed_event: Some(TimedStreamEvent {
                    scheme_id_uri: scte35_formats::SCTE35_SCHEME_ID_URI.to_owned(),
                    value: "1".to_owned(),
                    id: 77,
                    duration_ns: Some(10_000_000_000),
                    message_data: scte_payload.clone(),
                }),
                ..Default::default()
            }),
        })
        .await
        .unwrap();
    let (v1, a1) = sample_video_and_audio(1_000, 0x20);
    pub_h.send(v1).await.unwrap();
    pub_h.send(a1).await.unwrap();
    let media_body = warm.await.unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    pub_h.close().await.unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;

    let master_body = wait_for_200(env.port, "/hls/v1/live/subs_scte/master.m3u8").await;
    let master_text = std::str::from_utf8(&master_body).unwrap();
    assert!(master_text.contains("TYPE=SUBTITLES"), "{master_text}");
    let media_text = std::str::from_utf8(&media_body).unwrap();
    assert!(media_text.contains("#EXT-X-DATERANGE:"), "{media_text}");
    assert!(media_text.contains("SCTE35-OUT=0x"), "{media_text}");
    let subs_body = wait_for_200(env.port, "/hls/v1/live/subs_scte/subs.m3u8").await;
    let subs_text = std::str::from_utf8(&subs_body).unwrap();
    assert!(subs_text.contains(".vtt"), "{subs_text}");

    let mpd_body = wait_for_200(env.port, "/dash/v1/live/subs_scte/manifest.mpd").await;
    let mpd_text = std::str::from_utf8(&mpd_body).unwrap();
    assert!(mpd_text.contains("<EventStream"), "{mpd_text}");
    assert!(mpd_text.contains("<InbandEventStream"), "{mpd_text}");
    assert!(mpd_text.contains("contentType=\"text\""), "{mpd_text}");

    // Pull HLS with subtitles enabled.
    let hls_url = Url::parse(&format!(
        "http://127.0.0.1:{}/hls/v1/live/subs_scte/master.m3u8",
        env.port
    ))
    .unwrap();
    let (mut hls_sink, mut hls_rx) = frame_channel(64);
    let hls_task = tokio::spawn(async move {
        HlsClient::<NativeHttp1Backend>::new(HlsClientConfig {
            pull_subtitles: true,
            low_latency: false,
            session: SessionOptions::ordered(),
            ..Default::default()
        })
        .pull_into_sink(&hls_url, &mut hls_sink)
        .await
        .unwrap()
    });
    let mut hls_subs = 0usize;
    let mut hls_events = 0usize;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(item) = hls_rx.next().await {
            if let MediaFrame::Metadata { metadata, .. } = item.frame {
                if metadata
                    .subtitle
                    .as_ref()
                    .is_some_and(|s| s.payload.as_ref() == b"Hello subtitles")
                {
                    hls_subs += 1;
                }
                if metadata
                    .timed_event
                    .as_ref()
                    .is_some_and(|e| e.scheme_id_uri == scte35_formats::SCTE35_SCHEME_ID_URI)
                {
                    hls_events += 1;
                }
            }
        }
    })
    .await
    .expect("HLS subtitle pull timed out");
    hls_task.await.unwrap();
    assert!(hls_subs >= 1, "expected HLS WebVTT subtitle cue");
    assert!(hls_events >= 1, "expected HLS SCTE-35 event");

    // Pull DASH with subtitles enabled.
    let dash_url = Url::parse(&format!(
        "http://127.0.0.1:{}/dash/v1/live/subs_scte/manifest.mpd",
        env.port
    ))
    .unwrap();
    let (mut dash_sink, mut dash_rx) = frame_channel(64);
    let dash_task = tokio::spawn(async move {
        DashClient::<NativeHttp1Backend>::new(DashClientConfig {
            pull_subtitles: true,
            low_latency: false,
            session: SessionOptions::ordered(),
            ..Default::default()
        })
        .pull_into_sink(&dash_url, &mut dash_sink)
        .await
        .unwrap()
    });
    let mut dash_subs = 0usize;
    let mut dash_events = 0usize;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(item) = dash_rx.next().await {
            if let MediaFrame::Metadata { metadata, .. } = item.frame {
                if metadata
                    .subtitle
                    .as_ref()
                    .is_some_and(|s| s.payload.as_ref() == b"Hello subtitles")
                {
                    dash_subs += 1;
                }
                if metadata
                    .timed_event
                    .as_ref()
                    .is_some_and(|e| e.scheme_id_uri == scte35_formats::SCTE35_SCHEME_ID_URI)
                {
                    dash_events += 1;
                }
            }
        }
    })
    .await
    .expect("DASH subtitle pull timed out");
    dash_task.await.unwrap();
    assert!(dash_subs >= 1, "expected DASH CMAF subtitle sample");
    assert!(
        dash_events >= 1,
        "expected DASH SCTE-35 EventStream/emsg event"
    );

    // Verify TTML/IMSC1 subtitle packaging (`codecs="stpp"`) and DASH client pull.
    let imsc_sid = StreamIdentifier::new("live".into(), "subs_imsc".into()).unwrap();
    let mut imsc_pub = env
        .center
        .publish(PublishRequest::new(PublishProtocol::RTMP, imsc_sid))
        .await
        .unwrap();
    imsc_pub.ignore_control();
    let (vc, ac) = sample_configs();
    imsc_pub.send(vc).await.unwrap();
    imsc_pub.send(ac).await.unwrap();
    let warm_port = env.port;
    let warm_imsc = tokio::spawn(async move {
        wait_for_200(warm_port, "/dash/v1/live/subs_imsc/manifest.mpd").await
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    let (v0, a0) = sample_video_and_audio(0, 0x30);
    imsc_pub.send(v0).await.unwrap();
    imsc_pub.send(a0).await.unwrap();
    let ttml_bytes = Bytes::from_static(
        br#"<tt xmlns="http://www.w3.org/ns/ttml"><body><div><p begin="0s" end="1s">IMSC1</p></div></body></tt>"#,
    );
    imsc_pub
        .send(MediaFrame::Metadata {
            timestamp_nano: 200_000_000,
            metadata: Box::new(StreamMetadata {
                subtitle: Some(TimedSubtitleSample {
                    format: SubtitleFormat::TtmlImsc1,
                    duration_ns: 600_000_000,
                    cue_id: None,
                    settings: None,
                    language: Some("eng".to_owned()),
                    payload: ttml_bytes.clone(),
                }),
                ..Default::default()
            }),
        })
        .await
        .unwrap();
    let (v1, a1) = sample_video_and_audio(1_000, 0x40);
    imsc_pub.send(v1).await.unwrap();
    imsc_pub.send(a1).await.unwrap();
    let _ = warm_imsc.await.unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    imsc_pub.close().await.unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;

    let imsc_mpd = wait_for_200(env.port, "/dash/v1/live/subs_imsc/manifest.mpd").await;
    let imsc_mpd_text = std::str::from_utf8(&imsc_mpd).unwrap();
    assert!(imsc_mpd_text.contains("codecs=\"stpp\""), "{imsc_mpd_text}");
    let imsc_url = Url::parse(&format!(
        "http://127.0.0.1:{}/dash/v1/live/subs_imsc/manifest.mpd",
        env.port
    ))
    .unwrap();
    let (mut imsc_sink, mut imsc_rx) = frame_channel(64);
    let imsc_task = tokio::spawn(async move {
        DashClient::<NativeHttp1Backend>::new(DashClientConfig {
            pull_subtitles: true,
            low_latency: false,
            session: SessionOptions::ordered(),
            ..Default::default()
        })
        .pull_into_sink(&imsc_url, &mut imsc_sink)
        .await
        .unwrap()
    });
    let mut saw_imsc = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(item) = imsc_rx.next().await {
            if let MediaFrame::Metadata { metadata, .. } = item.frame
                && metadata.subtitle.as_ref().is_some_and(|s| {
                    s.format == SubtitleFormat::TtmlImsc1 && s.payload == ttml_bytes
                })
            {
                saw_imsc = true;
            }
        }
    })
    .await
    .expect("IMSC1 pull timed out");
    imsc_task.await.unwrap();
    assert!(saw_imsc, "expected DASH TTML/IMSC1 subtitle sample");

    env.stop().await;
}

#[tokio::test]
async fn vod_archive_mfra_http_range_206_416_auth_and_hls_dash_byterange_e2e() {
    let dir = tempfile::tempdir().unwrap();
    let vod_cfg = VodArchiveConfig::try_new(
        dir.path().to_path_buf(),
        NonZeroU64::new(16 * 1024 * 1024).unwrap(),
        NonZeroU64::new(32 * 1024 * 1024).unwrap(),
        true,
    )
    .unwrap();
    let auth = AdmissionService::new(Arc::new(TokenAuth), Arc::new(AllowAll));
    let env = TestHttpEnv::start(packager_config_with(None, None), Some(vod_cfg), auth).await;

    let sid = StreamIdentifier::new("live".into(), "vod_test".into()).unwrap();
    let mut pub_h = env
        .center
        .publish(PublishRequest::new(PublishProtocol::RTMP, sid))
        .await
        .unwrap();
    pub_h.ignore_control();
    let (vc, ac) = sample_configs();
    pub_h.send(vc).await.unwrap();
    pub_h.send(ac).await.unwrap();
    let auth_header = ("Authorization", "Bearer vod-secret-token");
    let warm_port = env.port;
    let warm = tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let (status, _, _) = raw_http(
                    warm_port,
                    HttpMethod::Get,
                    "/hls/v1/live/vod_test/index.m3u8",
                    &[("Authorization", "Bearer vod-secret-token")],
                )
                .await;
                if status == 200 {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap();
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    for (ts_ms, fill) in [(0u64, 0x01u8), (500, 0x02), (1_000, 0x03), (1_500, 0x04)] {
        let (v, a) = sample_video_and_audio(ts_ms, fill);
        pub_h.send(v).await.unwrap();
        pub_h.send(a).await.unwrap();
    }
    warm.await.unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    pub_h.close().await.unwrap();

    // Wait for atomic finalization of archive.cmfv, index.m3u8, manifest.mpd.
    let archive_path = dir
        .path()
        .join("live")
        .join("vod_test")
        .join("archive.cmfv");
    tokio::time::timeout(Duration::from_secs(5), async {
        while !archive_path.exists() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("expected live-to-VOD archive.cmfv to be finalized");

    let archive_bytes = std::fs::read(&archive_path).unwrap();
    let types = parse_box_types(&archive_bytes);
    assert!(types.contains(b"ftyp"), "{types:?}");
    assert!(types.contains(b"moov"), "{types:?}");
    assert!(types.contains(b"sidx"), "{types:?}");
    assert!(types.contains(b"moof"), "{types:?}");
    assert!(types.contains(b"mdat"), "{types:?}");
    assert_eq!(types.last().copied(), Some(*b"mfra"), "{types:?}");

    // Auth-before-disk: unauthenticated request to non-existent file returns 401, not 404.
    let (status, _, _) = raw_http(
        env.port,
        HttpMethod::Get,
        "/vod/v1/live/does_not_exist/archive.cmfv",
        &[],
    )
    .await;
    assert_eq!(status, 401, "expected 401 before disk lookup");

    // Path traversal rejected.
    let (status, _, _) = raw_http(
        env.port,
        HttpMethod::Get,
        "/vod/v1/live/vod_test/%2e%2e/archive.cmfv",
        &[auth_header],
    )
    .await;
    assert!(
        matches!(status, 400 | 403 | 404),
        "traversal status={status}"
    );

    // HEAD returns Accept-Ranges: bytes + exact Content-Length.
    let (status, headers, body) = raw_http(
        env.port,
        HttpMethod::Head,
        "/vod/v1/live/vod_test/archive.cmfv",
        &[auth_header],
    )
    .await;
    assert_eq!(status, 200);
    assert!(body.is_empty());
    assert_eq!(header_value(&headers, "accept-ranges"), Some("bytes"));
    assert_eq!(
        header_value(&headers, "content-length"),
        Some(archive_bytes.len().to_string().as_str())
    );

    // Valid single byte range -> 206 Partial Content.
    let (status, headers, body) = raw_http(
        env.port,
        HttpMethod::Get,
        "/vod/v1/live/vod_test/archive.cmfv",
        &[auth_header, ("Range", "bytes=0-63")],
    )
    .await;
    assert_eq!(status, 206);
    assert_eq!(body.as_ref(), &archive_bytes[..64]);
    assert_eq!(
        header_value(&headers, "content-range"),
        Some(format!("bytes 0-63/{}", archive_bytes.len()).as_str())
    );

    // RFC 9110 §14.1.2 / §14.2: unknown unit, multi-range, and reversed range are ignored (200 OK).
    for ignored in ["items=0-5", "bytes=0-1,2-3", "bytes=50-10"] {
        let (status, _, body) = raw_http(
            env.port,
            HttpMethod::Get,
            "/vod/v1/live/vod_test/archive.cmfv",
            &[auth_header, ("Range", ignored)],
        )
        .await;
        assert_eq!(status, 200, "expected 200 for ignored Range: {ignored}");
        assert_eq!(body.as_ref(), archive_bytes.as_slice());
    }

    // Out-of-bounds / zero-suffix valid byte-range requests -> 416.
    for bad in ["bytes=99999999-100000000", "bytes=-0"] {
        let (status, headers, _) = raw_http(
            env.port,
            HttpMethod::Get,
            "/vod/v1/live/vod_test/archive.cmfv",
            &[auth_header, ("Range", bad)],
        )
        .await;
        assert_eq!(status, 416, "expected 416 for Range: {bad}");
        assert_eq!(
            header_value(&headers, "content-range"),
            Some(format!("bytes */{}", archive_bytes.len()).as_str())
        );
    }

    // Pull HLS VOD byte-range playlist with Bearer header.
    let hls_url = Url::parse(&format!(
        "http://127.0.0.1:{}/vod/v1/live/vod_test/index.m3u8",
        env.port
    ))
    .unwrap();
    let bearer_headers = vec![("Authorization".to_owned(), format!("Bearer {TEST_TOKEN}"))];
    let (mut hls_sink, mut hls_rx) = frame_channel(64);
    let hls_headers = bearer_headers.clone();
    let hls_task = tokio::spawn(async move {
        HlsClient::<NativeHttp1Backend>::new(HlsClientConfig {
            session: SessionOptions::ordered(),
            extra_headers: hls_headers,
            low_latency: false,
            ..Default::default()
        })
        .pull_into_sink(&hls_url, &mut hls_sink)
        .await
        .unwrap()
    });
    let mut hls_video = 0usize;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(item) = hls_rx.next().await {
            if matches!(item.frame, MediaFrame::Video { .. }) {
                hls_video += 1;
            }
        }
    })
    .await
    .expect("HLS VOD pull timed out");
    hls_task.await.unwrap();
    assert_eq!(hls_video, 4, "expected all 4 archived HLS frames");

    // Pull DASH VOD `<SegmentBase>` MPD with Bearer header.
    let dash_url = Url::parse(&format!(
        "http://127.0.0.1:{}/vod/v1/live/vod_test/manifest.mpd",
        env.port
    ))
    .unwrap();
    let (mut dash_sink, mut dash_rx) = frame_channel(64);
    let dash_task = tokio::spawn(async move {
        DashClient::<NativeHttp1Backend>::new(DashClientConfig {
            session: SessionOptions::ordered(),
            extra_headers: bearer_headers,
            low_latency: false,
            ..Default::default()
        })
        .pull_into_sink(&dash_url, &mut dash_sink)
        .await
        .unwrap()
    });
    let mut dash_video = 0usize;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(item) = dash_rx.next().await {
            if matches!(item.frame, MediaFrame::Video { .. }) {
                dash_video += 1;
            }
        }
    })
    .await
    .expect("DASH VOD pull timed out");
    dash_task.await.unwrap();
    assert_eq!(
        dash_video, 4,
        "expected all 4 archived DASH SegmentBase frames"
    );

    env.stop().await;
}
