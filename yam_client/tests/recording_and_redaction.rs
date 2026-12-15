use std::{fs, path::Path};

use bytes::Bytes;
use codec_common::{
    FrameType, MediaFrameTimestamp,
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
};
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
    nalu::NalUnit,
    pps::Pps,
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
};
use hls_client::errors::HlsClientError;
use media_core::MediaFrame;
use mp4_adapter::cmaf::{CmafEvent, CmafSegmenter, CmafSegmenterConfig};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use tokio_util::sync::CancellationToken;
use wire_codec::WireDecode;
use yam_client::{
    cli::{
        FlvOutputMode, GlobalOpts, IcePolicyChoice, MoqUnderlayChoice, PaceMode, PullArgs,
        PullAssertions, RtspTransportMode, WhepModeChoice,
    },
    commands,
    errors::ClientError,
    pipeline::{
        run_fanout_pump,
        sinks::stats::spawn_stats_sink,
        sources::mp4::{Mp4SourceConfig, spawn_mp4_source},
    },
};

const SPS_NALU: &[u8] = &[
    0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x01, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10, 0x00,
    0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0x99, 0x60,
];
const PPS_NALU: &[u8] = &[0x68, 0xCB, 0x83, 0xCB, 0x20];
const IDR_NALU: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x10];
const NON_IDR_NALU: &[u8] = &[0x41, 0x9A, 0x24, 0x6C];

/// Build an H.264 CMAF init segment and 4 x 1-second 30 fps media segments (120 frames total).
fn build_4x30fps_cmaf_segments() -> (Bytes, Vec<Bytes>) {
    let sps = NalUnit::decode_exact(Bytes::from_static(SPS_NALU)).unwrap();
    let pps = NalUnit::decode_exact(Bytes::from_static(PPS_NALU)).unwrap();
    let avcc = AvcDecoderConfigurationRecord::try_from((
        &Sps::try_from(&sps).unwrap(),
        &Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap(),
    ))
    .unwrap();
    let idr = NalUnit::decode_exact(Bytes::from_static(IDR_NALU)).unwrap();
    let pframe = NalUnit::decode_exact(Bytes::from_static(NON_IDR_NALU)).unwrap();

    let mut seg = CmafSegmenter::new(CmafSegmenterConfig {
        expect_video: true,
        expect_audio: false,
        min_segment_duration_ns: 900_000_000,
        target_segment_duration_ns: 1_000_000_000,
        part_target_duration_ns: 250_000_000,
        max_segment_duration_ns: 2_000_000_000,
        ..Default::default()
    })
    .unwrap();

    let mut events = seg
        .push_frame(&MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::from(avcc)),
            layer_id: None,
        })
        .unwrap();

    // 120 frames across 4 x 1s GOPs (keyframes at 0, 30, 60, 90).
    for idx in 0..120u64 {
        let is_key = idx % 30 == 0;
        let ts_ns = (idx * 1_000_000_000) / 30;
        events.extend(
            seg.push_frame(&MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    if is_key {
                        FrameType::KeyFrame
                    } else {
                        FrameType::CodedFrames
                    },
                    MediaFrameTimestamp::with_timestamp_nano(ts_ns),
                ),
                payload: VideoFrameUnit::H264 {
                    nal_units: vec![if is_key { idr.clone() } else { pframe.clone() }],
                },
            })
            .unwrap(),
        );
    }
    events.extend(seg.finish().unwrap());

    let mut init = Bytes::new();
    let mut segments = Vec::new();
    for ev in events {
        match ev {
            CmafEvent::Init(i) => init = i.bytes,
            CmafEvent::Segment(s) => segments.push(s.bytes),
            CmafEvent::Part(_) => {}
        }
    }
    assert_eq!(segments.len(), 4);
    (init, segments)
}

fn default_pull_args(source: String, output: Option<std::path::PathBuf>) -> PullArgs {
    PullArgs {
        source,
        protocol: None,
        output,
        out_format: None,
        flv_mode: FlvOutputMode::Enhanced,
        discard: false,
        duration: None,
        max_frames: None,
        timeout: None,
        assertions: PullAssertions::default(),
        rtsp_transport: RtspTransportMode::Tcp,
        whep_mode: WhepModeChoice::ClientOffer,
        ice_policy: IcePolicyChoice::UdpAndTcp,
        ice_servers: Vec::new(),
        layer: None,
        switch_layer_after: Vec::new(),
        auto_layer_after: None,
        request_keyframe_after: None,
        ice_restart_after: None,
        ice_restart_rebind: false,
        moq_underlay: MoqUnderlayChoice::Auto,
        moq_fetch: None,
    }
}

fn assert_no_temp_files(dir: &Path) {
    for entry in fs::read_dir(dir).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(
            !name.contains(".yams-tmp-"),
            "leftover temporary file found in {}: {name}",
            dir.display()
        );
    }
}

async fn count_recorded_video_frames(path: &Path) -> u64 {
    let cancel = CancellationToken::new();
    let src = spawn_mp4_source(
        Mp4SourceConfig {
            input: path.display().to_string(),
            loop_input: false,
            pace: PaceMode::Asap,
            video_track_id: None,
            audio_track_id: None,
        },
        cancel.clone(),
    )
    .unwrap();
    let stats = spawn_stats_sink("verify");
    let rep = run_fanout_pump(src, vec![stats], None, None, cancel)
        .await
        .unwrap();
    rep.sinks[0].stats.as_ref().unwrap().video_frames
}

#[tokio::test]
async fn midstream_hls_pull_failure_preserves_existing_mp4_and_fmp4_recordings_without_temp_leak() {
    let (init_mp4, segments) = build_4x30fps_cmaf_segments();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let init = init_mp4.clone();
            let segs = segments.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                while let Ok(n) = sock.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("");
                    match path {
                        "/ok/index.m3u8" => {
                            let body = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-MAP:URI=\"/init.mp4\"\n#EXTINF:1.0,\n/seg_0.m4s\n#EXTINF:1.0,\n/seg_1.m4s\n#EXTINF:1.0,\n/seg_2.m4s\n#EXTINF:1.0,\n/seg_3.m4s\n#EXT-X-ENDLIST\n";
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                        }
                        "/fail_seg2/index.m3u8" => {
                            let body = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-MAP:URI=\"/init.mp4\"\n#EXTINF:1.0,\n/seg_0.m4s\n#EXTINF:1.0,\n/missing_seg_1.m4s\n#EXTINF:1.0,\n/seg_2.m4s\n#EXTINF:1.0,\n/seg_3.m4s\n#EXT-X-ENDLIST\n";
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                        }
                        "/init.mp4" => {
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\n\r\n",
                                init.len()
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            let _ = sock.write_all(&init).await;
                        }
                        "/missing_seg_1.m4s" => {
                            let _ = sock
                                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                                .await;
                        }
                        _ => {
                            if let Some(idx_str) = path
                                .strip_prefix("/seg_")
                                .and_then(|s| s.strip_suffix(".m4s"))
                                && let Ok(idx) = idx_str.parse::<usize>()
                                && idx < 4
                            {
                                let body = &segs[idx];
                                let hdr = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\n\r\n",
                                    body.len()
                                );
                                let _ = sock.write_all(hdr.as_bytes()).await;
                                let _ = sock.write_all(body).await;
                            }
                        }
                    }
                }
            });
        }
    });

    let dir = tempfile::tempdir().unwrap();

    // 1. Control run: full 4-segment VOD recording delivers and writes all 120 frames to `.mp4` and `.m4s`.
    let control_mp4 = dir.path().join("control.mp4");
    let control_m4s = dir.path().join("control.m4s");
    for out_path in [&control_mp4, &control_m4s] {
        let rep = commands::pull::execute(
            GlobalOpts::default(),
            default_pull_args(
                format!("http://{addr}/ok/index.m3u8"),
                Some(out_path.clone()),
            ),
        )
        .await
        .unwrap();
        assert_eq!(rep.frames_forwarded, 120);
        assert_eq!(count_recorded_video_frames(out_path).await, 120);
        assert_no_temp_files(dir.path());
    }

    // 2. Failure on segment #2 (`msn == 1`, after 30 frames of segment #1 have already flowed into
    //    the file sink!): MUST return `MissingSegment { msn: 1 }`, keep pre-existing `.mp4` and `.m4s`
    //    byte-for-byte unchanged, and leave zero `.yams-tmp-*` files behind!
    let existing_mp4 = dir.path().join("recorded.mp4");
    let existing_m4s = dir.path().join("recorded.m4s");
    let sentinel_mp4 = b"PRE_EXISTING_MP4_RECORDING_BYTES_MUST_STAY_INTACT";
    let sentinel_m4s = b"PRE_EXISTING_FMP4_RECORDING_BYTES_MUST_STAY_INTACT";
    fs::write(&existing_mp4, sentinel_mp4).unwrap();
    fs::write(&existing_m4s, sentinel_m4s).unwrap();

    for (out_path, expected_bytes) in [
        (&existing_mp4, sentinel_mp4.as_slice()),
        (&existing_m4s, sentinel_m4s.as_slice()),
    ] {
        let err = commands::pull::execute(
            GlobalOpts::default(),
            default_pull_args(
                format!("http://{addr}/fail_seg2/index.m3u8"),
                Some(out_path.clone()),
            ),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(
                err,
                ClientError::Hls(HlsClientError::MissingSegment { msn: 1 })
            ),
            "expected original MissingSegment {{ msn: 1 }} error for {}, got {err:?}",
            out_path.display()
        );
        assert_eq!(
            fs::read(out_path).unwrap(),
            expected_bytes,
            "pre-existing output file {} was overwritten on mid-stream failure!",
            out_path.display()
        );
        assert_no_temp_files(dir.path());
    }
}

#[tokio::test]
async fn cli_json_pull_report_redacts_initial_and_redirected_signed_urls_for_hls_and_dash() {
    let (init_mp4, segments) = build_4x30fps_cmaf_segments();
    let seg_0 = segments[0].clone();

    const INIT_SIG_HLS: &str = "SIG_INIT_HLS_TOKEN_ALPHA_8821";
    const REDIR_SIG_HLS: &str = "SIG_REDIRECT_HLS_TOKEN_BETA_9943";
    const INIT_SIG_DASH: &str = "SIG_INIT_DASH_TOKEN_GAMMA_5512";
    const REDIR_SIG_DASH: &str = "SIG_REDIRECT_DASH_TOKEN_DELTA_3378";

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let init = init_mp4.clone();
            let s0 = seg_0.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                while let Ok(n) = sock.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let target = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("");
                    let path = target.split('?').next().unwrap_or(target);
                    match path {
                        "/entry/master.m3u8" => {
                            let loc = format!("http://{addr}/real/index.m3u8?sig={REDIR_SIG_HLS}");
                            let resp = format!(
                                "HTTP/1.1 302 Found\r\nLocation: {loc}\r\nContent-Length: 0\r\n\r\n"
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                        }
                        "/real/index.m3u8" => {
                            let body = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-MAP:URI=\"/init.mp4\"\n#EXTINF:1.0,\n/seg_1.m4s\n#EXT-X-ENDLIST\n";
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                        }
                        "/entry/manifest.mpd" => {
                            let loc =
                                format!("http://{addr}/real/manifest.mpd?sig={REDIR_SIG_DASH}");
                            let resp = format!(
                                "HTTP/1.1 302 Found\r\nLocation: {loc}\r\nContent-Length: 0\r\n\r\n"
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                        }
                        "/real/manifest.mpd" => {
                            let mpd = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT1S" profiles="urn:mpeg:dash:profile:isoff-on-demand:2011" minBufferTime="PT1S">
  <Period id="0" duration="PT1S">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" duration="1000" startNumber="1" initialization="/init.mp4" media="/seg_$Number$.m4s"/>
      <Representation id="v0" bandwidth="1000000" width="640" height="360" codecs="avc1.42c01e"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/dash+xml\r\nContent-Length: {}\r\n\r\n{mpd}",
                                mpd.len()
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                        }
                        "/init.mp4" => {
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\n\r\n",
                                init.len()
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            let _ = sock.write_all(&init).await;
                        }
                        "/seg_1.m4s" => {
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\n\r\n",
                                s0.len()
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            let _ = sock.write_all(&s0).await;
                        }
                        _ => {
                            let _ = sock
                                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                                .await;
                        }
                    }
                }
            });
        }
    });

    // 1. HLS pull report serialized via CLI JSON path.
    let hls_rep = commands::pull::execute(
        GlobalOpts::default(),
        default_pull_args(
            format!("http://{addr}/entry/master.m3u8?sig={INIT_SIG_HLS}"),
            None,
        ),
    )
    .await
    .unwrap();
    assert_eq!(hls_rep.frames_forwarded, 30);
    let hls_json = serde_json::to_string_pretty(&serde_json::json!({
        "pipeline": hls_rep,
        "assertions_passed": true,
        "assertion_failures": Option::<String>::None,
    }))
    .unwrap();
    assert!(
        !hls_json.contains(INIT_SIG_HLS),
        "HLS CLI JSON leaked initial URL signature:\n{hls_json}"
    );
    assert!(
        !hls_json.contains(REDIR_SIG_HLS),
        "HLS CLI JSON leaked redirected final_url signature:\n{hls_json}"
    );
    assert_eq!(
        hls_rep.source.target.as_deref(),
        Some(format!("http://{addr}/entry/master.m3u8?[REDACTED]").as_str())
    );
    assert_eq!(
        hls_rep.source.detail.as_ref().unwrap()["final_url"].as_str(),
        Some(format!("http://{addr}/real/index.m3u8?[REDACTED]").as_str())
    );

    // 2. DASH pull report serialized via CLI JSON path.
    let dash_rep = commands::pull::execute(
        GlobalOpts::default(),
        default_pull_args(
            format!("http://{addr}/entry/manifest.mpd?sig={INIT_SIG_DASH}"),
            None,
        ),
    )
    .await
    .unwrap();
    assert_eq!(dash_rep.frames_forwarded, 30);
    let dash_json = serde_json::to_string_pretty(&serde_json::json!({
        "pipeline": dash_rep,
        "assertions_passed": true,
        "assertion_failures": Option::<String>::None,
    }))
    .unwrap();
    assert!(
        !dash_json.contains(INIT_SIG_DASH),
        "DASH CLI JSON leaked initial URL signature:\n{dash_json}"
    );
    assert!(
        !dash_json.contains(REDIR_SIG_DASH),
        "DASH CLI JSON leaked redirected final_url signature:\n{dash_json}"
    );
    assert_eq!(
        dash_rep.source.target.as_deref(),
        Some(format!("http://{addr}/entry/manifest.mpd?[REDACTED]").as_str())
    );
    assert_eq!(
        dash_rep.source.detail.as_ref().unwrap()["final_url"].as_str(),
        Some(format!("http://{addr}/real/manifest.mpd?[REDACTED]").as_str())
    );
}
