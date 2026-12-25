//! End-to-end integration tests for traditional `.ts` HLS playback in `hls-client`:
//! mapless VOD, live sliding-window + `#EXT-X-SKIP`, `#EXT-X-DISCONTINUITY`,
//! audio-only & split A+V renditions, and missing segment / CC discontinuity policies.

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use client_utils::{
    http::native::NativeHttp1Backend,
    sink::{SessionOptions, frame_channel},
};
use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{AudioCodecCommon, AudioConfig, AudioFormat, AudioFrameInfo},
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
};
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
    nalu::NalUnit,
    pps::Pps,
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
};
use futures::StreamExt;
use hls_client::client::{HlsClient, HlsClientConfig};
use media_core::MediaFrame;
use mpegts_adapter::{MpegTsMuxConfig, MpegTsMuxer};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use tokio_util::bytes::{Bytes, BytesMut};
use url::Url;
use wire_codec::WireDecode;

const SPS: &[u8] = &[
    0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x01, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10, 0x00,
    0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0x99, 0x60,
];
const PPS: &[u8] = &[0x68, 0xCB, 0x83, 0xCB, 0x20];
const IDR: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x10];
const NON_IDR: &[u8] = &[0x41, 0x9A, 0x24, 0x6C];
const AAC_RDB: &[u8] = &[0x21, 0x1A, 0x45, 0x67, 0x89, 0xAB];

fn mux_av_segment(start_ns: u64, with_video: bool, with_audio: bool) -> Vec<u8> {
    let mut mux = MpegTsMuxer::new(MpegTsMuxConfig::default()).unwrap();
    let mut out = BytesMut::new();
    let sps_nal = NalUnit::decode_exact(Bytes::from_static(SPS)).unwrap();
    let pps_nal = NalUnit::decode_exact(Bytes::from_static(PPS)).unwrap();
    let avcc = AvcDecoderConfigurationRecord::try_from((
        &Sps::try_from(&sps_nal).unwrap(),
        &Pps::try_from((ChromaFormatIdc::Chroma420, &pps_nal)).unwrap(),
    ))
    .unwrap();
    let asc = AudioSpecificConfig::parse(&[0x12, 0x10]).unwrap();
    let audio_fmt = AudioFormat::try_from(&asc).unwrap();

    if with_video {
        mux.push_frame(
            &MediaFrame::VideoConfig {
                timestamp_nano: start_ns,
                config: Box::new(VideoConfig::from(avcc)),
                layer_id: None,
            },
            &mut out,
        )
        .unwrap();
    }
    if with_audio {
        mux.push_frame(
            &MediaFrame::AudioConfig {
                timestamp_nano: start_ns,
                audio_format: audio_fmt,
                config: Box::new(AudioConfig::AAC(Box::new(asc))),
            },
            &mut out,
        )
        .unwrap();
    }
    if with_video {
        // Keyframe with positive B-frame CTS (pts > dts), followed by non-IDR.
        mux.push_frame(
            &MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::new(start_ns + 40_000_000, start_ns),
                ),
                payload: VideoFrameUnit::H264 {
                    nal_units: vec![NalUnit::decode_exact(Bytes::from_static(IDR)).unwrap()],
                },
            },
            &mut out,
        )
        .unwrap();
        mux.push_frame(
            &MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    FrameType::CodedFrames,
                    MediaFrameTimestamp::new(start_ns + 40_000_000, start_ns + 40_000_000),
                ),
                payload: VideoFrameUnit::H264 {
                    nal_units: vec![NalUnit::decode_exact(Bytes::from_static(NON_IDR)).unwrap()],
                },
            },
            &mut out,
        )
        .unwrap();
    }
    if with_audio {
        mux.push_frame(
            &MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::AAC,
                    FrameType::CodedFrames,
                    audio_fmt.sample_rate,
                    audio_fmt.sample_format,
                    audio_fmt.channels,
                    start_ns,
                ),
                payload: Bytes::from_static(AAC_RDB),
            },
            &mut out,
        )
        .unwrap();
    }
    out.to_vec()
}

async fn serve_routes(routes: HashMap<String, (String, Vec<u8>)>) -> Url {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let routes = Arc::new(routes);
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let routes = routes.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let Ok(n) = sock.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let line = std::str::from_utf8(&buf[..n])
                    .unwrap_or("")
                    .lines()
                    .next()
                    .unwrap_or("");
                let path = line.split_whitespace().nth(1).unwrap_or("/");
                let resp = if let Some((ct, body)) = routes.get(path) {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    (hdr, body.as_slice())
                } else {
                    (
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_owned(),
                        &[][..],
                    )
                };
                let _ = sock.write_all(resp.0.as_bytes()).await;
                let _ = sock.write_all(resp.1).await;
            });
        }
    });
    Url::parse(&format!("http://{addr}")).unwrap()
}

#[tokio::test]
async fn vod_ts_hls_flushes_unbounded_pes_and_preserves_bframe_cts() {
    let seg0 = mux_av_segment(0, true, true);
    let seg1 = mux_av_segment(1_000_000_000, true, true);
    let m3u8 = "\
#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:1
#EXT-X-MEDIA-SEQUENCE:0
#EXTINF:1.0,
seg0.ts
#EXT-X-DISCONTINUITY
#EXTINF:1.0,
seg1.ts
#EXT-X-ENDLIST
";
    let mut routes = HashMap::new();
    routes.insert(
        "/index.m3u8".to_owned(),
        (
            "application/vnd.apple.mpegurl".to_owned(),
            m3u8.as_bytes().to_vec(),
        ),
    );
    routes.insert("/seg0.ts".to_owned(), ("video/mp2t".to_owned(), seg0));
    routes.insert("/seg1.ts".to_owned(), ("video/mp2t".to_owned(), seg1));
    let base = serve_routes(routes).await;

    let (mut sink, rx) = frame_channel(64);
    let report = HlsClient::<NativeHttp1Backend>::new(HlsClientConfig {
        session: SessionOptions::ordered(),
        low_latency: false,
        ..Default::default()
    })
    .pull(&base.join("/index.m3u8").unwrap(), &mut sink, None)
    .await
    .unwrap();
    drop(sink);
    let frames: Vec<_> = rx.collect().await;

    assert_eq!(report.segments_fetched, 2);
    let video_frames: Vec<_> = frames
        .iter()
        .filter_map(|f| match &f.frame {
            MediaFrame::Video { frame_info, .. } => Some(frame_info),
            _ => None,
        })
        .collect();
    assert_eq!(
        video_frames.len(),
        4,
        "expected 2 frames per segment flushed at EOF"
    );
    assert_eq!(
        video_frames[0].timestamp.pts() - video_frames[0].timestamp.dts(),
        40_000_000,
        "positive B-frame CTS must survive TS HLS demux"
    );
    assert!(
        frames
            .iter()
            .any(|f| matches!(f.frame, MediaFrame::Audio { .. }))
    );
}

#[tokio::test]
async fn audio_only_and_split_av_ts_hls_work_without_ext_x_map() {
    let audio_seg = mux_av_segment(0, false, true);
    let video_seg = mux_av_segment(0, true, false);
    let audio_m3u8 =
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXTINF:1.0,\na0.ts\n#EXT-X-ENDLIST\n";
    let video_m3u8 =
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXTINF:1.0,\nv0.ts\n#EXT-X-ENDLIST\n";
    let master_m3u8 = "#EXTM3U\n#EXT-X-VERSION:4\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"main\",DEFAULT=YES,AUTOSELECT=YES,URI=\"audio.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=500000,AUDIO=\"aud\"\nvideo.m3u8\n";

    let mut routes = HashMap::new();
    routes.insert(
        "/audio.m3u8".to_owned(),
        (
            "application/vnd.apple.mpegurl".to_owned(),
            audio_m3u8.as_bytes().to_vec(),
        ),
    );
    routes.insert(
        "/video.m3u8".to_owned(),
        (
            "application/vnd.apple.mpegurl".to_owned(),
            video_m3u8.as_bytes().to_vec(),
        ),
    );
    routes.insert(
        "/master.m3u8".to_owned(),
        (
            "application/vnd.apple.mpegurl".to_owned(),
            master_m3u8.as_bytes().to_vec(),
        ),
    );
    routes.insert("/a0.ts".to_owned(), ("video/mp2t".to_owned(), audio_seg));
    routes.insert("/v0.ts".to_owned(), ("video/mp2t".to_owned(), video_seg));
    let base = serve_routes(routes).await;

    // 1. Audio-only playlist
    let (mut sink, rx) = frame_channel(32);
    HlsClient::<NativeHttp1Backend>::new(HlsClientConfig {
        session: SessionOptions::ordered(),
        low_latency: false,
        ..Default::default()
    })
    .pull(&base.join("/audio.m3u8").unwrap(), &mut sink, None)
    .await
    .unwrap();
    drop(sink);
    let audio_frames: Vec<_> = rx.collect().await;
    assert!(
        audio_frames
            .iter()
            .any(|f| matches!(f.frame, MediaFrame::Audio { .. }))
    );
    assert!(
        !audio_frames
            .iter()
            .any(|f| matches!(f.frame, MediaFrame::Video { .. }))
    );

    // 2. Split video + audio renditions
    let (mut sink, rx) = frame_channel(32);
    HlsClient::<NativeHttp1Backend>::new(HlsClientConfig {
        session: SessionOptions::ordered(),
        low_latency: false,
        ..Default::default()
    })
    .pull(&base.join("/master.m3u8").unwrap(), &mut sink, None)
    .await
    .unwrap();
    drop(sink);
    let split_frames: Vec<_> = rx.collect().await;
    assert!(
        split_frames
            .iter()
            .any(|f| matches!(f.frame, MediaFrame::Video { .. }))
    );
    assert!(
        split_frames
            .iter()
            .any(|f| matches!(f.frame, MediaFrame::Audio { .. }))
    );
}

#[tokio::test]
async fn live_ts_hls_handles_ext_x_skip_delta_and_missing_segment_policy() {
    let seg0 = mux_av_segment(0, true, true);
    let seg1 = mux_av_segment(1_000_000_000, true, true);
    let hits = Arc::new(AtomicUsize::new(0));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits_srv = hits.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let hits_srv = hits_srv.clone();
            let seg0 = seg0.clone();
            let seg1 = seg1.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let Ok(n) = sock.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let line = std::str::from_utf8(&buf[..n])
                    .unwrap_or("")
                    .lines()
                    .next()
                    .unwrap_or("");
                let path = line.split_whitespace().nth(1).unwrap_or("/");
                let (status, ct, body): (&str, &str, Vec<u8>) = if path.starts_with("/live.m3u8") {
                    let c = hits_srv.fetch_add(1, Ordering::Relaxed);
                    let text = if c == 0 {
                        "#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:1\n#EXT-X-SERVER-CONTROL:CAN-SKIP-UNTIL=6.0\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:1.0,\nseg0.ts\n".to_owned()
                    } else {
                        "#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:1\n#EXT-X-SERVER-CONTROL:CAN-SKIP-UNTIL=6.0\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-SKIP:SKIPPED-SEGMENTS=1\n#EXTINF:1.0,\nseg1.ts\n#EXT-X-ENDLIST\n".to_owned()
                    };
                    ("200 OK", "application/vnd.apple.mpegurl", text.into_bytes())
                } else if path == "/seg0.ts" {
                    ("200 OK", "video/mp2t", seg0)
                } else if path == "/seg1.ts" {
                    ("200 OK", "video/mp2t", seg1)
                } else if path.starts_with("/missing.m3u8") {
                    (
                        "200 OK",
                        "application/vnd.apple.mpegurl",
                        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXTINF:1.0,\nmissing.ts\n#EXTINF:1.0,\nseg1.ts\n#EXT-X-ENDLIST\n"
                            .as_bytes()
                            .to_vec(),
                    )
                } else {
                    ("404 Not Found", "text/plain", Vec::new())
                };
                let hdr = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(hdr.as_bytes()).await;
                let _ = sock.write_all(&body).await;
            });
        }
    });
    let base = Url::parse(&format!("http://{addr}")).unwrap();

    // 1. Live delta playlist with #EXT-X-SKIP and no #EXT-X-MAP
    let (mut sink, rx) = frame_channel(64);
    let report = HlsClient::<NativeHttp1Backend>::new(HlsClientConfig {
        session: SessionOptions::default(),
        low_latency: true,
        ..Default::default()
    })
    .pull(&base.join("/live.m3u8").unwrap(), &mut sink, None)
    .await
    .unwrap();
    drop(sink);
    let live_frames: Vec<_> = rx.collect().await;
    assert_eq!(report.segments_fetched, 2);
    assert!(
        live_frames
            .iter()
            .any(|f| matches!(f.frame, MediaFrame::Video { .. }))
    );

    // 2. Missing segment fails under Ordered
    let (mut sink, _rx) = frame_channel(32);
    let err = HlsClient::<NativeHttp1Backend>::new(HlsClientConfig {
        session: SessionOptions::ordered(),
        low_latency: false,
        read_idle_timeout: Duration::from_secs(2),
        ..Default::default()
    })
    .pull(&base.join("/missing.m3u8").unwrap(), &mut sink, None)
    .await;
    assert!(
        err.is_err(),
        "ordered mode must fail on missing .ts segment"
    );

    // 3. Missing segment skips and recovers at next segment keyframe under Live
    let (mut sink, rx) = frame_channel(32);
    let report = HlsClient::<NativeHttp1Backend>::new(HlsClientConfig {
        session: SessionOptions::default(),
        low_latency: false,
        read_idle_timeout: Duration::from_secs(2),
        ..Default::default()
    })
    .pull(&base.join("/missing.m3u8").unwrap(), &mut sink, None)
    .await
    .unwrap();
    drop(sink);
    let recovered: Vec<_> = rx.collect().await;
    assert_eq!(report.segments_skipped, 1);
    assert!(recovered.iter().any(|f| f.frame.is_video_key_frame()));
}

#[tokio::test]
async fn p1_4_and_p1_7_ordered_truncation_and_split_av_ts_origin_sync() {
    // 1. Ordered mode rejects truncated trailing bytes on .ts segment.
    let mut truncated_seg = mux_av_segment(0, true, true);
    truncated_seg.truncate(truncated_seg.len() - 17);
    let mut routes = HashMap::new();
    routes.insert(
        "/trunc.m3u8".to_owned(),
        (
            "application/vnd.apple.mpegurl".to_owned(),
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXTINF:1.0,\nseg.ts\n#EXT-X-ENDLIST\n"
                .as_bytes()
                .to_vec(),
        ),
    );
    routes.insert(
        "/seg.ts".to_owned(),
        ("video/mp2t".to_owned(), truncated_seg),
    );

    // 2. Split A+V .ts HLS without EXT-X-MAP aligns audio offset 200ms after video start.
    let video_seg = mux_av_segment(1_000_000_000, true, false);
    let audio_seg = mux_av_segment(1_200_000_000, false, true);
    routes.insert("/v0.ts".to_owned(), ("video/mp2t".to_owned(), video_seg));
    routes.insert("/a0.ts".to_owned(), ("video/mp2t".to_owned(), audio_seg));
    routes.insert(
        "/video.m3u8".to_owned(),
        (
            "application/vnd.apple.mpegurl".to_owned(),
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXTINF:1.0,\nv0.ts\n#EXT-X-ENDLIST\n"
                .as_bytes()
                .to_vec(),
        ),
    );
    routes.insert(
        "/audio.m3u8".to_owned(),
        (
            "application/vnd.apple.mpegurl".to_owned(),
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXTINF:1.0,\na0.ts\n#EXT-X-ENDLIST\n"
                .as_bytes()
                .to_vec(),
        ),
    );
    routes.insert(
        "/master.m3u8".to_owned(),
        (
            "application/vnd.apple.mpegurl".to_owned(),
            "#EXTM3U\n#EXT-X-VERSION:4\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"main\",DEFAULT=YES,AUTOSELECT=YES,URI=\"audio.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=500000,AUDIO=\"aud\"\nvideo.m3u8\n"
                .as_bytes()
                .to_vec(),
        ),
    );
    let base = serve_routes(routes).await;

    let (mut sink, _rx) = frame_channel(32);
    let err = HlsClient::<NativeHttp1Backend>::new(HlsClientConfig {
        session: SessionOptions::ordered(),
        low_latency: false,
        read_idle_timeout: Duration::from_secs(2),
        ..Default::default()
    })
    .pull(&base.join("/trunc.m3u8").unwrap(), &mut sink, None)
    .await;
    assert!(
        err.is_err(),
        "ordered mode must reject truncated .ts segment"
    );

    let (mut sink, rx) = frame_channel(32);
    HlsClient::<NativeHttp1Backend>::new(HlsClientConfig {
        session: SessionOptions::ordered(),
        low_latency: false,
        read_idle_timeout: Duration::from_secs(2),
        ..Default::default()
    })
    .pull(&base.join("/master.m3u8").unwrap(), &mut sink, None)
    .await
    .unwrap();
    drop(sink);
    let frames: Vec<_> = rx.collect().await;
    let first_video_dts = frames
        .iter()
        .find_map(|f| match &f.frame {
            MediaFrame::Video { frame_info, .. } => Some(frame_info.timestamp.dts()),
            _ => None,
        })
        .expect("video frame");
    let first_audio_ts = frames
        .iter()
        .find_map(|f| match &f.frame {
            MediaFrame::Audio { frame_info, .. } => Some(frame_info.timestamp_nano),
            _ => None,
        })
        .expect("audio frame");
    assert_eq!(first_video_dts, 0);
    assert_eq!(
        first_audio_ts, 200_000_000,
        "companion audio .ts must preserve 200 ms offset relative to video without EXT-X-MAP"
    );
}
