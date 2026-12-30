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
        FlvOutputMode, GlobalOpts, IcePolicyChoice, MoqPublishModeChoice, MoqUnderlayChoice,
        PaceMode, PipeArgs, ProtocolChoice, PullArgs, PullAssertions, RtspTransportMode,
        SyntheticArgs, WhepModeChoice,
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

fn avc_parameters_and_idr() -> (AvcDecoderConfigurationRecord, NalUnit) {
    let sps = NalUnit::decode_exact(Bytes::from_static(SPS_NALU)).unwrap();
    let pps = NalUnit::decode_exact(Bytes::from_static(PPS_NALU)).unwrap();
    let avcc = AvcDecoderConfigurationRecord::try_from((
        &Sps::try_from(&sps).unwrap(),
        &Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap(),
    ))
    .unwrap();
    let idr = NalUnit::decode_exact(Bytes::from_static(IDR_NALU)).unwrap();
    (avcc, idr)
}

/// Build an H.264 CMAF init segment and 4 x 1-second 30 fps media segments (120 frames total).
fn build_4x30fps_cmaf_segments() -> (Bytes, Vec<Bytes>) {
    let (avcc, idr) = avc_parameters_and_idr();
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
        moq: Default::default(),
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

const AV2_IVF: &[u8] = include_bytes!("../../analyzer/inputs/tests/svt-av2.ivf");

fn av2_clip() -> (Bytes, mp4_adapter::cmaf::CmafSegment) {
    use codec_common::video::reader::parse_to_nal_units;

    // Repeat the independently decodable first SVT sample. In av02 the
    // delimiter is omitted and the sequence header moves to av2C.
    let key = parse_to_nal_units(&AV2_IVF[44..286], VideoCodecCommon::AV2, None).unwrap();
    let VideoFrameUnit::Av2 { unit } = &key else {
        unreachable!()
    };
    let mut mux = CmafSegmenter::new(CmafSegmenterConfig {
        expect_audio: false,
        ..Default::default()
    })
    .unwrap();
    let mut events = mux
        .push_frame(&MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::from(unit.config().unwrap().clone())),
            layer_id: None,
        })
        .unwrap();
    // A long middle sample is continuous, and the last duration must
    // survive recording even though it differs from the previous step.
    for (ms, duration_ms) in [(0, 20), (20, 80), (100, 20)] {
        events.extend(
            mux.push_frame(&MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AV2,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_ms(ms).with_decode_duration_ns(
                        std::num::NonZeroU64::new(duration_ms * 1_000_000),
                    ),
                ),
                payload: key.clone(),
            })
            .unwrap(),
        );
    }
    events.extend(mux.finish().unwrap());
    let [
        CmafEvent::Init(init),
        CmafEvent::Part(_),
        CmafEvent::Segment(segment),
    ] = <[CmafEvent; 3]>::try_from(events).unwrap()
    else {
        panic!("expected a single AV2 segment");
    };
    (init.bytes, segment)
}

fn verify_av2_recording(bytes: &[u8], fragmented: bool) {
    use media_core::sample::SamplePayload;
    use mp4_adapter::demux::Mp4Demuxer;

    let mut demux = Mp4Demuxer::open(std::io::Cursor::new(bytes), Default::default()).unwrap();
    assert_eq!(demux.file_info().is_fragmented, fragmented);
    assert_eq!(demux.file_info().video_codec, Some(VideoCodecCommon::AV2));
    assert!(matches!(
        demux.next_frame().unwrap(),
        Some(MediaFrame::Metadata { .. })
    ));
    let Some(MediaFrame::VideoConfig { config, .. }) = demux.next_frame().unwrap() else {
        panic!("missing AV2 configuration");
    };
    let VideoConfig::Av2(config) = *config else {
        panic!("wrong video configuration");
    };
    assert!(config.sequence_is_external());
    assert_eq!(&bytes[config.sequence_offset()..][..22], &AV2_IVF[46..68]);
    for (ns, ticks) in [(0, 1800), (20_000_000, 7200), (100_000_000, 1800)] {
        let record = demux.next_frame_with_source().unwrap().unwrap();
        assert!(record.frame.is_video_key_frame());
        assert_eq!(record.frame.get_decode_timestamp_ns(), ns);
        assert_eq!(record.frame.get_presentation_timestamp_ns(), ns);
        let SamplePayload::Data { span, clock } = record.source.unwrap().payload else {
            panic!("missing AV2 sample location");
        };
        assert_eq!((clock.timescale.get(), clock.duration), (90_000, ticks));
        let offset = (demux.boxes()[record.media_box.unwrap()].start + span.offset) as usize;
        assert_eq!(&bytes[offset..][..span.size as usize], &AV2_IVF[68..286]);
    }
    assert!(demux.next_frame().unwrap().is_none());
}

#[tokio::test]
async fn av2_pull_checks_the_codec_and_records_http_fmp4_hls_and_dash() {
    use clap::Parser;
    use client_utils::http::serve_get_responses;
    use yam_client::{
        cli::{ClientCli, Command, VideoCodecExpect},
        pipeline::sinks::stats::evaluate_assertions,
    };

    let (init, segment) = av2_clip();
    let fmp4 = [&init[..], &segment.raw_moof_mdat[..]].concat();
    let master = br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=100000,CODECS="av02.0000M"
video.m3u8
"#;
    let playlist = br#"#EXTM3U
#EXT-X-VERSION:7
#EXT-X-TARGETDURATION:1
#EXT-X-MAP:URI="init.mp4"
#EXTINF:0.12,
seg-1.m4s
#EXT-X-ENDLIST
"#;
    let mpd = br#"<MPD type="static" minBufferTime="PT1S" profiles="live" mediaPresentationDuration="PT0.12S">
        <Period><AdaptationSet mimeType="video/mp4" codecs="av02.0000M">
        <SegmentTemplate initialization="init.mp4" media="seg-$Number$.m4s" timescale="1000" duration="120"/>
        <Representation id="main" bandwidth="100000"/>
        </AdaptationSet></Period></MPD>"#;
    let dir = tempfile::tempdir().unwrap();
    type Responses<'a> = &'a [(&'a str, &'a [u8])];
    let cases: [(&str, &str, Responses<'_>); 3] = [
        ("httpfmp4", "direct.mp4", &[("/stream.mp4", &fmp4)]),
        (
            "hls",
            "hls.m4s",
            &[
                ("/master.m3u8", master),
                ("/video.m3u8", playlist),
                ("/init.mp4", &init),
                ("/seg-1.m4s", &segment.bytes),
            ],
        ),
        (
            "dash",
            "dash.mp4",
            &[
                ("/manifest.mpd", mpd),
                ("/init.mp4", &init),
                ("/seg-1.m4s", &segment.bytes),
            ],
        ),
    ];
    for (protocol, name, responses) in cases {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}{}",
            listener.local_addr().unwrap(),
            responses[0].0
        );
        let output = dir.path().join(name);
        let cli = ClientCli::try_parse_from([
            "yam_client",
            "pull",
            &url,
            "--protocol",
            protocol,
            "--expect-video",
            "av2",
            "--expect-audio",
            "none",
            "--min-video-frames",
            "3",
            "--check-monotonic-pts",
            "-o",
            output.to_str().unwrap(),
        ])
        .unwrap();
        let Command::Pull(play) = cli.command else {
            unreachable!()
        };
        let assertions = play.assertions.clone();
        assert_eq!(assertions.expect_video, Some(VideoCodecExpect::Av2));
        let ((), result) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(
                serve_get_responses(listener, responses),
                commands::pull::execute(cli.global, *play)
            )
        })
        .await
        .unwrap();
        let report = result.unwrap();
        assert_eq!(report.source.kind, protocol);
        let stats = report.sinks[0].stats.as_ref().unwrap();
        assert_eq!(stats.video_codec.as_deref(), Some("AV2"));
        assert_eq!(
            (
                stats.video_config_count,
                stats.video_frames,
                stats.video_keyframes
            ),
            (1, 3, 3)
        );
        evaluate_assertions(stats, &assertions).unwrap();
        assert!(
            evaluate_assertions(
                stats,
                &PullAssertions {
                    expect_video: Some(VideoCodecExpect::Av1),
                    ..assertions
                }
            )
            .is_err()
        );

        let bytes = fs::read(&output).unwrap();
        assert_eq!(report.sinks[1].bytes_sent, bytes.len() as u64);
        assert_eq!(report.sinks[1].frames_consumed, 3);
        verify_av2_recording(&bytes, name.ends_with(".m4s"));
        assert_no_temp_files(dir.path());
    }
}

async fn count_recorded_video_frames(path: &Path) -> u64 {
    let cancel = CancellationToken::new();
    let src = spawn_mp4_source(
        Mp4SourceConfig {
            input: path.display().to_string(),
            loop_input: false,
            pace: PaceMode::Asap,
            video_track: None,
            audio_track: None,
            cenc_keys: Default::default(),
            include_subtitles: false,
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
        let mut args = default_pull_args(
            format!("http://{addr}/ok/index.m3u8"),
            Some(out_path.clone()),
        );
        args.protocol = Some(ProtocolChoice::Hls);
        let rep = commands::pull::execute(GlobalOpts::default(), args)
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
        let mut args = default_pull_args(
            format!("http://{addr}/fail_seg2/index.m3u8"),
            Some(out_path.clone()),
        );
        args.protocol = Some(ProtocolChoice::Hls);
        let err = commands::pull::execute(GlobalOpts::default(), args)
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
                        "/PRIVATE_ENTRY/master.m3u8" => {
                            let loc = format!(
                                "http://{addr}/PRIVATE_REDIRECT/index.m3u8?sig={REDIR_SIG_HLS}"
                            );
                            let resp = format!(
                                "HTTP/1.1 302 Found\r\nLocation: {loc}\r\nContent-Length: 0\r\n\r\n"
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                        }
                        "/PRIVATE_REDIRECT/index.m3u8" => {
                            let body = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-MAP:URI=\"/init.mp4\"\n#EXTINF:1.0,\n/seg_1.m4s\n#EXT-X-ENDLIST\n";
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                        }
                        "/PRIVATE_ENTRY/manifest.mpd" => {
                            let loc = format!(
                                "http://{addr}/PRIVATE_REDIRECT/manifest.mpd?sig={REDIR_SIG_DASH}"
                            );
                            let resp = format!(
                                "HTTP/1.1 302 Found\r\nLocation: {loc}\r\nContent-Length: 0\r\n\r\n"
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                        }
                        "/PRIVATE_REDIRECT/manifest.mpd" => {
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
    let mut hls_args = default_pull_args(
        format!("http://{addr}/PRIVATE_ENTRY/master.m3u8?sig={INIT_SIG_HLS}"),
        None,
    );
    hls_args.protocol = Some(ProtocolChoice::Hls);
    let hls_rep = commands::pull::execute(GlobalOpts::default(), hls_args)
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
        !hls_json.contains("PRIVATE_"),
        "CLI report includes a stream key"
    );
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
        Some(format!("http://{addr}").as_str())
    );
    assert_eq!(
        hls_rep.source.detail.as_ref().unwrap()["final_url"].as_str(),
        Some(format!("http://{addr}").as_str())
    );

    // 2. DASH pull report serialized via CLI JSON path.
    let mut dash_args = default_pull_args(
        format!("http://{addr}/PRIVATE_ENTRY/manifest.mpd?sig={INIT_SIG_DASH}"),
        None,
    );
    dash_args.protocol = Some(ProtocolChoice::Dash);
    let dash_rep = commands::pull::execute(GlobalOpts::default(), dash_args)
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
        !dash_json.contains("PRIVATE_"),
        "CLI report includes a stream key"
    );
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
        Some(format!("http://{addr}").as_str())
    );
    assert_eq!(
        dash_rep.source.detail.as_ref().unwrap()["final_url"].as_str(),
        Some(format!("http://{addr}").as_str())
    );
}

fn default_pipe_args(input: String, outputs: Vec<String>) -> PipeArgs {
    PipeArgs {
        input,
        outputs,
        in_format: None,
        out_format: None,
        in_protocol: None,
        out_protocol: None,
        ivf_pts_as_dts: None,
        input_rate: None,
        loop_input: false,
        pace: PaceMode::Asap,
        video_track: None,
        audio_track: None,
        flv_mode: FlvOutputMode::Enhanced,
        duration: None,
        max_frames: None,
        synthetic: SyntheticArgs::default(),
        rtsp_transport: RtspTransportMode::Tcp,
        whep_mode: WhepModeChoice::ClientOffer,
        ice_policy: IcePolicyChoice::UdpAndTcp,
        ice_servers: Vec::new(),
        moq_underlay: MoqUnderlayChoice::Auto,
        moq_publish_mode: MoqPublishModeChoice::Publish,
    }
}

fn write_short_avc_movie(in_mp4: &Path) {
    write_avc_movie(in_mp4, 30, 25, 0);
}

fn write_avc_movie(in_mp4: &Path, frames: u64, fps: u64, opus_packets: u64) {
    use codec_common::audio::{
        AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, OpusConfig, SampleFormat,
        SampleRate,
    };
    use mp4_adapter::mux::Mp4Muxer;
    use std::io::Cursor;
    let sps = NalUnit::decode_exact(Bytes::from_static(SPS_NALU)).unwrap();
    let pps = NalUnit::decode_exact(Bytes::from_static(PPS_NALU)).unwrap();
    let avcc = AvcDecoderConfigurationRecord::try_from((
        &Sps::try_from(&sps).unwrap(),
        &Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap(),
    ))
    .unwrap();
    let idr = NalUnit::decode_exact(Bytes::from_static(IDR_NALU)).unwrap();
    let pframe = NalUnit::decode_exact(Bytes::from_static(NON_IDR_NALU)).unwrap();

    let mut cursor = Cursor::new(Vec::new());
    let mut muxer = Mp4Muxer::new(&mut cursor);
    muxer
        .write_frame(&MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::from(avcc)),
            layer_id: None,
        })
        .unwrap();
    if opus_packets != 0 {
        let config = AudioConfig::Opus(OpusConfig::default());
        muxer
            .write_frame(&MediaFrame::AudioConfig {
                timestamp_nano: 0,
                audio_format: config.audio_format().unwrap(),
                config: Box::new(config),
            })
            .unwrap();
        for n in 0..opus_packets {
            muxer
                .write_frame(&MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        AudioCodecCommon::OPUS,
                        FrameType::KeyFrame,
                        SampleRate::Hz48000,
                        SampleFormat::S16,
                        ChannelLayout::Stereo,
                        n * 20_000_000,
                    ),
                    payload: Bytes::from_static(&[0xf8, 0xff, 0xfe]),
                })
                .unwrap();
        }
    }
    for idx in 0..frames {
        let is_key = idx == 0;
        muxer
            .write_frame(&MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    if is_key {
                        FrameType::KeyFrame
                    } else {
                        FrameType::CodedFrames
                    },
                    MediaFrameTimestamp::with_timestamp_nano(idx * 1_000_000_000 / fps),
                ),
                payload: VideoFrameUnit::H264 {
                    nal_units: vec![if is_key { idr.clone() } else { pframe.clone() }],
                },
            })
            .unwrap();
    }
    muxer.finish().unwrap();
    fs::write(in_mp4, cursor.into_inner()).unwrap();
}

#[tokio::test]
async fn pipe_preserves_selected_eac3_confirmed_after_two_video_keyframes() {
    use codec_common::audio::{AudioCodecCommon, AudioConfig, AudioFrameInfo};
    use mp4_adapter::{demux::Mp4Demuxer, mux::Fmp4Muxer};
    use yam_client::cli::Mp4TrackChoice;

    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("av.m4s");
    let payload = Bytes::from_static(include_bytes!("../../codec/ac3/tests/mono.eac3"));
    let codec = AudioCodecCommon::EAC3;
    let audio = AudioConfig::from_inband_frame(codec, payload.clone()).unwrap();
    let format = audio.audio_format().unwrap();
    let (avcc, idr) = avc_parameters_and_idr();
    let mut mux = Fmp4Muxer::new(fs::File::create(&input).unwrap(), Default::default());
    mux.write_frame(&MediaFrame::VideoConfig {
        timestamp_nano: 0,
        config: Box::new(VideoConfig::from(avcc)),
        layer_id: None,
    })
    .unwrap();
    mux.write_frame(&MediaFrame::audio_config(0, audio.clone()).unwrap())
        .unwrap();
    for ms in [0, 40] {
        mux.write_frame(&MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_ms(ms),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![idr.clone()],
            },
        })
        .unwrap();
    }
    mux.write_frame(&MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            codec,
            FrameType::CodedFrames,
            format.sample_rate,
            format.sample_format,
            format.channels,
            80_000_000,
        ),
        payload: payload.clone(),
    })
    .unwrap();
    mux.finish().unwrap();

    // dec3 is intentionally not published until the real sample validates it.
    let open =
        |path: &Path| Mp4Demuxer::open(fs::File::open(path).unwrap(), Default::default()).unwrap();
    let mut source = open(&input);
    let audio_id = source.file_info().audio_track_id.unwrap();
    let mut preceding = 0;
    while let Some(frame) = source.next_frame().unwrap() {
        if let MediaFrame::AudioConfig { config, .. } = &frame {
            assert!(config.same_stream_config(&audio));
            break;
        }
        preceding += usize::from(frame.is_video_key_frame());
    }
    assert_eq!(preceding, 2);
    for (index, choice) in [
        None,
        Some(Mp4TrackChoice::Id(audio_id.try_into().unwrap())),
        Some(Mp4TrackChoice::Disabled),
    ]
    .into_iter()
    .enumerate()
    {
        let output = dir.path().join(format!("out-{index}.m4s"));
        let mut args = default_pipe_args(
            input.display().to_string(),
            vec![output.display().to_string()],
        );
        args.audio_track = choice;
        commands::pipe::execute(GlobalOpts::default(), args)
            .await
            .unwrap();
        let mut recorded = open(&output);
        let mut videos = Vec::new();
        let mut audios = Vec::new();
        let mut configured = false;
        while let Some(frame) = recorded.next_frame().unwrap() {
            match frame {
                MediaFrame::Video { frame_info, .. } => videos.push(frame_info.timestamp.dts()),
                MediaFrame::AudioConfig { config, .. } => {
                    assert!(config.same_stream_config(&audio));
                    configured = true;
                }
                MediaFrame::Audio {
                    frame_info,
                    payload: actual,
                } => {
                    assert!(configured);
                    assert_eq!(actual, payload);
                    audios.push(frame_info.timestamp_nano);
                }
                _ => {}
            }
        }
        assert_eq!(videos, [0, 40_000_000]);
        if matches!(choice, Some(Mp4TrackChoice::Disabled)) {
            assert!(audios.is_empty() && !configured);
            assert!(recorded.file_info().audio_track_id.is_none());
        } else {
            assert_eq!(audios, [80_000_000]);
        }
    }
    assert_no_temp_files(dir.path());
}

#[tokio::test]
async fn mp4_track_selection_reports_missing_media_and_respects_explicit_choices() {
    use yam_client::cli::Mp4TrackChoice;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("partial.mp4");
    write_avc_movie(&path, 15, 15, 50);
    let mut args = default_pipe_args(path.display().to_string(), vec!["stats".into()]);
    let run = |args| commands::pipe::execute(GlobalOpts::default(), args);
    let all = run(args.clone()).await.unwrap();
    let info = all.source.detail.unwrap();
    let video_id = info["video_track_id"].as_u64().unwrap() as u32;
    assert_eq!(info["track_selection"]["status"], "complete");
    assert_eq!(info["track_selection"]["skipped"], serde_json::json!([]));
    args.audio_track = Some(Mp4TrackChoice::Disabled);
    let video = run(args.clone()).await.unwrap();
    let details = video.source.detail.unwrap();
    assert_eq!(details["track_selection"]["requested"]["audio"], "none");
    assert_eq!(details["track_selection"]["status"], "complete");
    assert_eq!(video.frames_forwarded, 15);
    args.video_track = Some(Mp4TrackChoice::Disabled);
    assert!(matches!(
        run(args.clone()).await,
        Err(ClientError::InvalidArgument(_))
    ));

    // Keep the AVC sample entry addressable and corrupt only its configuration.
    let mut bytes = fs::read(&path).unwrap();
    let avcc = bytes.windows(4).position(|b| b == b"avcC").unwrap();
    bytes[avcc + 4] = 7;
    fs::write(&path, bytes).unwrap();
    args.audio_track = None;
    let audio = run(args.clone()).await.unwrap();
    assert_eq!(audio.frames_forwarded, 50);
    assert_eq!(
        audio.source.detail.unwrap()["track_selection"]["status"],
        "complete"
    );
    args.video_track = None;
    let partial = run(args.clone()).await.unwrap();
    let detail = partial.source.detail.unwrap();
    assert_eq!(
        detail["track_selection"],
        serde_json::json!({
            "status": "partial",
            "requested": { "video": "auto", "audio": "auto" },
            "selected": { "video": null, "audio": info["audio_track_id"] },
            "skipped": [{ "track_id": video_id, "kind": "video", "reason": "h264.config_version" }],
        })
    );
    args.video_track = Some(Mp4TrackChoice::Id(video_id.try_into().unwrap()));
    let output = dir.path().join("explicit.mp4");
    args.outputs = vec![output.display().to_string()];
    let error = run(args.clone()).await.unwrap_err();
    assert!(error.public_message().contains("h264.config_version"));
    assert!(!output.exists());
    args.input = "synthetic".into();
    assert!(matches!(
        run(args).await,
        Err(ClientError::InvalidArgument(_))
    ));
}

#[tokio::test]
async fn short_mp4_loops_repeat_the_selected_decode_span_without_rounding_each_pass() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("loop.mp4");
    for (frames, opus_packets) in [(22u64, 0u64), (60, 0), (22, 75)] {
        write_avc_movie(&path, frames, 15, opus_packets);
        let cancel = CancellationToken::new();
        let mut source = spawn_mp4_source(
            Mp4SourceConfig {
                input: path.display().to_string(),
                loop_input: true,
                pace: PaceMode::Asap,
                video_track: None,
                audio_track: None,
                cenc_keys: Default::default(),
                include_subtitles: false,
            },
            cancel.clone(),
        )
        .unwrap();
        let (mut video, mut audio) = (vec![], vec![]);
        while video.len() < (frames * 4) as usize || audio.len() < (opus_packets * 4) as usize {
            let frame = source.rx.recv().await.unwrap();
            let dts = frame.get_decode_timestamp_ns();
            match frame {
                MediaFrame::Video { .. } => video.push(dts),
                MediaFrame::Audio { .. } => audio.push(dts),
                _ => {}
            }
        }
        cancel.cancel();
        source.task.await.unwrap().unwrap();
        for pass in 0..4u64 {
            let offset =
                ((pass * frames * 1_000_000_000 + 7) / 15).max(pass * opus_packets * 20_000_000);
            for n in 0..frames {
                assert_eq!(
                    video[(pass * frames + n) as usize],
                    offset + n * 1_000_000_000 / 15
                );
            }
            for n in 0..opus_packets {
                assert_eq!(
                    audio[(pass * opus_packets + n) as usize],
                    offset + n * 20_000_000
                );
            }
        }
    }
}

#[tokio::test]
async fn local_flv_requires_a_complete_eof_before_looping_or_publishing_outputs() {
    use std::time::Duration;

    use httpflv_client::errors::HttpFlvClientError;

    let dir = tempfile::tempdir().unwrap();
    let movie = dir.path().join("seed.mp4");
    let input = dir.path().join("PRIVATE.flv");
    let output = dir.path().join("recording.mp4");
    let tap = dir.path().join("tap.jsonl");
    write_short_avc_movie(&movie);
    let seed = default_pipe_args(
        movie.display().to_string(),
        vec![input.display().to_string()],
    );
    let report = commands::pipe::execute(GlobalOpts::default(), seed)
        .await
        .unwrap();
    assert_eq!(report.frames_forwarded, 30);
    assert_eq!(
        report.source.bytes_received,
        Some(fs::metadata(&movie).unwrap().len())
    );
    let mut bytes = fs::read(&input).unwrap();
    let args = default_pipe_args(
        input.display().to_string(),
        vec![output.display().to_string()],
    );
    let report = commands::pipe::execute(GlobalOpts::default(), args.clone())
        .await
        .unwrap();
    assert_eq!(report.frames_forwarded, 30);

    // Stop a looping source with a full channel. An unaccepted frame must
    // neither block shutdown nor count towards the source report.
    let cancel = CancellationToken::new();
    let mut source = yam_client::pipeline::sources::flv::spawn_flv_source(
        args.input.clone(),
        true,
        PaceMode::Asap,
        cancel.clone(),
    )
    .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while source.rx.capacity() != 0 {
            tokio::task::yield_now().await;
        }
        cancel.cancel();
        let report = source.task.await.unwrap().unwrap();
        let mut accepted = 0;
        while let Some(frame) = source.rx.recv().await {
            accepted += u64::from(matches!(frame, MediaFrame::Video { .. }));
        }
        assert!(accepted > 30);
        assert_eq!(report.frames_emitted, accepted);
    })
    .await
    .expect("full source channel must be interruptible");

    // Both the complete prefix and the damaged record fit in one read.
    // Only the final back-pointer is wrong. Preserve earlier video frames
    // before returning the original input error.
    let mut damaged = bytes.clone();
    *damaged.last_mut().unwrap() ^= 1;
    fs::write(&input, damaged).unwrap();
    let mut source = yam_client::pipeline::sources::flv::spawn_flv_source(
        args.input.clone(),
        false,
        PaceMode::Asap,
        CancellationToken::new(),
    )
    .unwrap();
    let mut accepted = 0;
    while let Some(frame) = source.rx.recv().await {
        accepted += usize::from(matches!(frame, MediaFrame::Video { .. }));
    }
    assert_eq!(accepted, 29);
    let error = source.task.await.unwrap().unwrap_err();
    assert!(matches!(
        yams_diagnostics::find_source::<HttpFlvClientError>(&error),
        Some(HttpFlvClientError::InvalidPreviousTagSize { .. })
    ));

    let tag_offset = bytes.len() as u64;
    bytes.extend_from_slice(&[9, 0, 0]);
    fs::write(&output, b"original movie").unwrap();
    fs::write(&tap, b"original tap").unwrap();
    for (payload, stage, offset, looping) in [
        (&bytes[..], "tag", tag_offset, false),
        (&bytes[..], "tag", tag_offset, true),
        (&bytes[..3], "header", 0, false),
    ] {
        fs::write(&input, payload).unwrap();
        let global = GlobalOpts {
            tap_out: Some(tap.clone()),
            ..Default::default()
        };
        let mut attempt = args.clone();
        attempt.loop_input = looping;
        // A loop must fail on the first truncated pass without reaching this limit.
        attempt.max_frames = Some(45);
        let err = commands::pipe::execute(global, attempt).await.unwrap_err();
        assert!(
            matches!(yams_diagnostics::find_source::<HttpFlvClientError>(&err),
                Some(HttpFlvClientError::UnexpectedEof { stage: actual, offset: start, buffered: 3 })
                    if *actual == stage && *start == offset
            ),
            "{err:?}"
        );
        let message = err.public_message();
        assert!(
            message.contains("flv.unexpected_eof") && message.contains("flv.finish_input"),
            "{message}"
        );
        assert!(!message.contains("PRIVATE"));
        assert_eq!(fs::read(&output).unwrap(), b"original movie");
        assert_eq!(fs::read(&tap).unwrap(), b"original tap");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 4);
        assert_no_temp_files(dir.path());
    }
}

#[tokio::test]
async fn short_input_eof_does_not_replace_protocol_setup_with_write_idle_timeout() {
    use std::time::Duration;

    use client_utils::{dial::DialStage, errors::ClientUtilsError};
    use rtmp_client::errors::RtmpClientError;
    use rtsp_client::errors::RtspClientError;

    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("short.mp4");
    write_short_avc_movie(&input);
    for scheme in ["rtmp", "rtsp", "http"] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let path = if scheme == "http" {
            "/whip/live/s"
        } else {
            "/live/s"
        };
        let output = format!("{scheme}://{}{path}", listener.local_addr().unwrap());
        let mut args = default_pipe_args(input.display().to_string(), vec![output]);
        if scheme == "http" {
            args.out_protocol = Some(ProtocolChoice::Whip);
        }
        args.max_frames = Some(8);
        let global = GlobalOpts {
            connect_timeout: Duration::from_secs(2),
            idle_timeout: Duration::from_millis(80),
            ..Default::default()
        };
        let mut pipe = tokio::spawn(commands::pipe::execute(global, args));
        let (mut peer, _) = tokio::select! {
            result = listener.accept() => result.unwrap(),
            result = &mut pipe => panic!("{scheme} failed before connection: {result:?}"),
        };
        // The peer sees the first request but withholds the handshake reply.
        assert!(peer.read(&mut [0; 4096]).await.unwrap() > 0);
        assert!(
            tokio::time::timeout(Duration::from_millis(350), &mut pipe)
                .await
                .is_err(),
            "{scheme}: premature cancellation after source EOF"
        );
        let err = tokio::time::timeout(Duration::from_secs(5), pipe)
            .await
            .expect("setup must still time out")
            .unwrap()
            .unwrap_err();
        match (scheme, &err) {
            ("rtmp", ClientError::Rtmp(RtmpClientError::ClientUtils(cause)))
            | ("rtsp", ClientError::Rtsp(RtspClientError::ClientUtils(cause))) => {
                assert!(matches!(
                    cause,
                    ClientUtilsError::Network(client_utils::errors::NetworkError::DialTimeout(
                        DialStage::Protocol
                    ))
                ));
            }
            ("http", ClientError::WebRtc(_)) => assert!(
                err.to_string().contains("timeout") || err.to_string().contains("timed out"),
                "{err}"
            ),
            _ => panic!("wrong setup error for {scheme}: {err}"),
        }
    }
}

#[tokio::test]
async fn tap_out_is_rejected_before_matrix_or_turn_setup() {
    use clap::Parser;
    use yam_client::cli::ClientCli;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("capture.jsonl");
    fs::write(&file, b"previous").unwrap();
    let file = file.to_str().unwrap();
    for args in [
        [
            "yam_client",
            "matrix",
            "--tap-out",
            file,
            "--http",
            "invalid",
        ],
        [
            "yam_client",
            "--tap-out",
            file,
            "turn",
            "invalid",
            "--count=1",
        ],
    ] {
        let err = yam_client::run(ClientCli::try_parse_from(args).unwrap())
            .await
            .unwrap_err();
        assert!(
            matches!(&err, ClientError::InvalidArgument(reason) if reason.contains("--tap-out")),
            "{err}"
        );
        assert_eq!(fs::read(file).unwrap(), b"previous");
        assert_no_temp_files(dir.path());
    }
}

#[tokio::test]
async fn pipe_multi_output_cmaf_upload_delayed_500_vs_200_preserves_or_replaces_existing_file_atomically()
 {
    use std::{
        sync::{
            Arc, Mutex,
            atomic::{AtomicU16, Ordering},
        },
        time::Duration,
    };

    let dir = tempfile::tempdir().unwrap();
    let in_mp4 = dir.path().join("in.mp4");
    write_short_avc_movie(&in_mp4);

    let out_mp4 = dir.path().join("out.mp4");
    let sentinel = b"SENTINEL_PRE_EXISTING_MP4_BEFORE_UPLOAD";
    fs::write(&out_mp4, sentinel).unwrap();

    let status_to_return = Arc::new(AtomicU16::new(500));
    let observed_before_response: Arc<Mutex<Option<Vec<u8>>>> = Arc::new(Mutex::new(None));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let status_srv = status_to_return.clone();
    let observed_srv = observed_before_response.clone();
    let out_mp4_srv = out_mp4.clone();

    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let status_code = status_srv.load(Ordering::SeqCst);
            let observed = observed_srv.clone();
            let check_path = out_mp4_srv.clone();
            tokio::spawn(async move {
                // Read entire chunked HTTP upload body until `0\r\n\r\n` terminator.
                let mut acc = Vec::new();
                let mut tmp = [0u8; 8192];
                while let Ok(n) = sock.read(&mut tmp).await {
                    if n == 0 {
                        break;
                    }
                    acc.extend_from_slice(&tmp[..n]);
                    if acc.windows(5).any(|w| w == b"0\r\n\r\n") {
                        break;
                    }
                }
                // Wait 150 ms AFTER reading the entire upload body, then snapshot `out.mp4`
                // RIGHT BEFORE sending the HTTP status code!
                tokio::time::sleep(Duration::from_millis(150)).await;
                *observed.lock().unwrap() = fs::read(&check_path).ok();

                let resp = if status_code == 200 {
                    "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                };
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let cmaf_url = format!("http://{addr}/cmaf/v1/live/upload_test");

    let tap = dir.path().join("capture.jsonl");
    fs::write(&tap, sentinel).unwrap();
    let global = GlobalOpts {
        tap_out: Some(tap.clone()),
        ..Default::default()
    };
    // 1. Delayed HTTP 500: `out.mp4` MUST still contain `sentinel` both BEFORE 500 is sent
    //    and AFTER `commands::pipe::execute` returns `Err`, with zero `.yams-tmp-*` files leaked!
    status_to_return.store(500, Ordering::SeqCst);
    let mut args = default_pipe_args(
        in_mp4.display().to_string(),
        vec![out_mp4.display().to_string(), cmaf_url.clone()],
    );
    args.out_protocol = Some(ProtocolChoice::Cmaf);
    let err = commands::pipe::execute(global.clone(), args)
        .await
        .expect_err("delayed HTTP 500 from CMAF upload sink must fail pipeline");
    let _ = err;
    assert_eq!(
        observed_before_response.lock().unwrap().as_deref(),
        Some(sentinel.as_slice()),
        "existing out.mp4 was replaced BEFORE server even sent HTTP 500!"
    );
    assert_eq!(
        fs::read(&out_mp4).unwrap(),
        sentinel,
        "existing out.mp4 must remain intact when sibling CMAF upload fails with HTTP 500"
    );
    assert_eq!(fs::read(&tap).unwrap(), sentinel);
    assert_no_temp_files(dir.path());

    // 2. Delayed HTTP 200: `out.mp4` is still `sentinel` before 200 is sent, and atomically
    //    replaced with the 30-frame MP4 once 200 is received, with zero `.yams-tmp-*` files leaked!
    *observed_before_response.lock().unwrap() = None;
    status_to_return.store(200, Ordering::SeqCst);
    let mut args = default_pipe_args(
        in_mp4.display().to_string(),
        vec![out_mp4.display().to_string(), cmaf_url],
    );
    args.out_protocol = Some(ProtocolChoice::Cmaf);
    let rep = commands::pipe::execute(global, args)
        .await
        .expect("delayed HTTP 200 from CMAF upload sink must succeed");
    assert_eq!(rep.frames_forwarded, 30);
    assert_eq!(
        observed_before_response.lock().unwrap().as_deref(),
        Some(sentinel.as_slice()),
        "existing out.mp4 must not be replaced until sibling upload confirms 200 OK"
    );
    assert_eq!(count_recorded_video_frames(&out_mp4).await, 30);
    let capture = fs::read_to_string(&tap).unwrap();
    assert!(!capture.is_empty());
    assert!(
        capture
            .lines()
            .all(|line| serde_json::from_str::<serde_json::Value>(line).is_ok())
    );
    assert_no_temp_files(dir.path());
}

#[tokio::test]
async fn pipe_steady_1fps_h264_preserves_4s_duration_in_mp4_and_fmp4() {
    use mp4_adapter::{
        demux::{Mp4DemuxConfig, Mp4Demuxer},
        mux::Mp4Muxer,
    };
    use mp4_formats::{boxes::MovieFragmentBox, fourcc::FourCC, header::BoxHeader};
    use std::io::Cursor;
    use wire_codec::ByteReader;

    let dir = tempfile::tempdir().unwrap();
    let in_1fps = dir.path().join("in_1fps.mp4");
    {
        let sps = NalUnit::decode_exact(Bytes::from_static(SPS_NALU)).unwrap();
        let pps = NalUnit::decode_exact(Bytes::from_static(PPS_NALU)).unwrap();
        let avcc = AvcDecoderConfigurationRecord::try_from((
            &Sps::try_from(&sps).unwrap(),
            &Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap(),
        ))
        .unwrap();
        let idr = NalUnit::decode_exact(Bytes::from_static(IDR_NALU)).unwrap();

        let mut cursor = Cursor::new(Vec::new());
        let mut muxer = Mp4Muxer::new(&mut cursor);
        muxer
            .write_frame(&MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(VideoConfig::from(avcc)),
                layer_id: None,
            })
            .unwrap();
        for sec in 0..4u64 {
            muxer
                .write_frame(&MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::AVC,
                        FrameType::KeyFrame,
                        MediaFrameTimestamp::with_timestamp_nano(sec * 1_000_000_000),
                    ),
                    payload: VideoFrameUnit::H264 {
                        nal_units: vec![idr.clone()],
                    },
                })
                .unwrap();
        }
        muxer.finish().unwrap();
        fs::write(&in_1fps, cursor.into_inner()).unwrap();
    }

    let out_mp4 = dir.path().join("out_1fps.mp4");
    let out_m4s = dir.path().join("out_1fps.m4s");
    let rep = commands::pipe::execute(
        GlobalOpts::default(),
        default_pipe_args(
            in_1fps.display().to_string(),
            vec![out_mp4.display().to_string(), out_m4s.display().to_string()],
        ),
    )
    .await
    .unwrap();
    assert_eq!(rep.frames_forwarded, 4);
    assert_eq!(count_recorded_video_frames(&out_mp4).await, 4);
    assert_eq!(count_recorded_video_frames(&out_m4s).await, 4);
    assert_no_temp_files(dir.path());

    // Verify standard MP4 duration is 4.000000s (not 3.033333s).
    let mp4_data = fs::read(&out_mp4).unwrap();
    let demux = Mp4Demuxer::open(Cursor::new(mp4_data), Mp4DemuxConfig::default()).unwrap();
    assert_eq!(demux.file_info().duration_ns, 4_000_000_000);

    // Verify fMP4 total `trun` duration across all 4 fragments is 360_000 ticks (4.000000s at 90 kHz).
    let fmp4_data = Bytes::from(fs::read(&out_m4s).unwrap());
    let mut rdr = ByteReader::new(fmp4_data);
    let mut total_fmp4_ticks = 0u64;
    while rdr.remaining() > 0 {
        let hdr = BoxHeader::decode(&mut rdr).unwrap();
        let len = hdr.payload_size.unwrap() as usize;
        let payload = rdr.read_bytes(len).unwrap();
        if hdr.box_type == FourCC::MOOF {
            let moof = MovieFragmentBox::decode_exact(payload).unwrap();
            for traf in &moof.trafs {
                for trun in &traf.truns {
                    for s in &trun.samples {
                        let dur = s.duration.expect("fMP4 sample duration");
                        assert_eq!(
                            dur, 90_000,
                            "each 1fps frame must have 1.0s (90000 tick) duration"
                        );
                        total_fmp4_ticks += u64::from(dur);
                    }
                }
            }
        }
    }
    assert_eq!(total_fmp4_ticks, 360_000);
}

#[tokio::test]
async fn invalid_or_duplicate_file_targets_fail_before_starting_the_input() {
    let dir = tempfile::tempdir().unwrap();
    let existing = dir.path().join("old.mp4");
    let blocked = dir.path().join("blocked.mp4");
    fs::write(&existing, b"old").unwrap();
    fs::create_dir(&blocked).unwrap();
    fs::create_dir(dir.path().join("sub")).unwrap();
    for other in [blocked, existing.clone(), dir.path().join("sub/../old.mp4")] {
        let args = default_pipe_args(
            dir.path().join("missing.mp4").display().to_string(),
            vec![existing.display().to_string(), other.display().to_string()],
        );
        let err = commands::pipe::execute(GlobalOpts::default(), args)
            .await
            .unwrap_err();
        assert!(
            matches!(err, yam_client::errors::ClientError::InvalidArgument(_)),
            "{err}"
        );
        assert_eq!(fs::read(&existing).unwrap(), b"old");
        assert_no_temp_files(dir.path());
    }
}

#[tokio::test]
async fn local_input_cannot_alias_a_tap_or_recording_in_pipe_or_push() {
    use clap::Parser;
    use yam_client::cli::{ClientCli, Command};

    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("original.mp4");
    let link = dir.path().join("alias.mp4");
    fs::write(&input, b"original").unwrap();
    fs::hard_link(&input, &link).unwrap();
    #[cfg(unix)]
    let inputs = {
        let symlink = dir.path().join("symlink.mp4");
        std::os::unix::fs::symlink(&input, &symlink).unwrap();
        vec![input.clone(), link, symlink]
    };
    #[cfg(not(unix))]
    let inputs = vec![input.clone(), link];
    for name in inputs {
        let global = GlobalOpts {
            tap_out: Some(input.clone()),
            ..Default::default()
        };
        let path = name.to_str().unwrap();
        let pipe = default_pipe_args(path.into(), vec!["stats".into()]);
        let err = commands::pipe::execute(global.clone(), pipe)
            .await
            .unwrap_err();
        assert_eq!(fs::read(&input).unwrap(), b"original");
        assert!(matches!(err, ClientError::InvalidArgument(_)), "{err}");
        let record = default_pipe_args(path.into(), vec![input.display().to_string()]);
        assert!(matches!(
            commands::pipe::execute(GlobalOpts::default(), record).await,
            Err(ClientError::InvalidArgument(_))
        ));
        let Command::Push(push) = ClientCli::try_parse_from([
            "yam_client",
            "push",
            "rtmp://127.0.0.1:1/live/test",
            "--source",
            "mp4",
            "-i",
            path,
        ])
        .unwrap()
        .command
        else {
            unreachable!()
        };
        assert!(matches!(
            commands::push::execute(global, push).await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert_eq!(fs::read(&input).unwrap(), b"original");
        assert_no_temp_files(dir.path());
    }
}

#[tokio::test]
async fn invalid_inputs_do_not_create_or_truncate_tap_files() {
    let dir = tempfile::tempdir().unwrap();
    let tap = dir.path().join("capture.jsonl");
    let global = GlobalOpts {
        tap_out: Some(tap.clone()),
        ..Default::default()
    };
    let invalid = dir.path().join("invalid.mp4");
    fs::write(&invalid, b"broken container").unwrap();
    for existing in [false, true] {
        if existing {
            fs::write(&tap, b"previous capture").unwrap();
        }
        for input in [
            invalid.display().to_string(),
            dir.path().join("missing.flv").display().to_string(),
            "unsupported://host/media".into(),
        ] {
            let args = default_pipe_args(input, vec!["stats".into()]);
            commands::pipe::execute(global.clone(), args)
                .await
                .unwrap_err();
            assert_eq!(tap.exists(), existing);
            if existing {
                assert_eq!(fs::read(&tap).unwrap(), b"previous capture");
            }
            assert_no_temp_files(dir.path());
        }
        let missing_protocol = default_pull_args("http://127.0.0.1:1/test.m3u8".into(), None);
        let err = commands::pull::execute(global.clone(), missing_protocol)
            .await
            .unwrap_err();
        assert!(matches!(err, ClientError::InvalidArgument(_)), "{err}");
        assert_eq!(tap.exists(), existing);
        if existing {
            assert_eq!(fs::read(&tap).unwrap(), b"previous capture");
        }
        assert_no_temp_files(dir.path());
        let mut args = default_pull_args("http://127.0.0.1:1/test.m3u8".into(), None);
        args.protocol = Some(ProtocolChoice::Hls);
        let bad_headers = GlobalOpts {
            headers: vec!["bad header".into()],
            ..global.clone()
        };
        commands::pull::execute(bad_headers, args)
            .await
            .unwrap_err();
        assert_eq!(tap.exists(), existing);
        if existing {
            assert_eq!(fs::read(&tap).unwrap(), b"previous capture");
        }
        assert_no_temp_files(dir.path());
    }
}

#[tokio::test]
async fn tap_cannot_truncate_a_recording_through_another_name() {
    let dir = tempfile::tempdir().unwrap();
    let existing = dir.path().join("old.mp4");
    let alias = dir.path().join("tap.jsonl");
    fs::write(&existing, b"original").unwrap();
    fs::hard_link(&existing, &alias).unwrap();
    let global = GlobalOpts {
        tap_out: Some(alias),
        ..Default::default()
    };
    let args = default_pipe_args("synthetic".into(), vec![existing.display().to_string()]);
    assert!(matches!(
        commands::pipe::execute(global.clone(), args).await,
        Err(ClientError::InvalidArgument(_))
    ));
    let mut args = default_pull_args(
        "http://127.0.0.1:1/test.m3u8".into(),
        Some(existing.clone()),
    );
    args.protocol = Some(ProtocolChoice::Hls);
    assert!(matches!(
        commands::pull::execute(global, args).await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert_eq!(fs::read(existing).unwrap(), b"original");
    assert_no_temp_files(dir.path());
}

#[tokio::test]
async fn pipe_whip_201_answer_without_ice_establishment_fails_and_preserves_sibling_recording() {
    use std::time::Duration;
    use webrtc_client::errors::{WebRtcClientError, WebRtcTimeout};

    let dir = tempfile::tempdir().unwrap();
    let in_mp4 = dir.path().join("in_whip.mp4");
    write_short_avc_movie(&in_mp4);

    let out_mp4 = dir.path().join("sibling_whip.mp4");
    let sentinel = b"SENTINEL_EXISTING_MP4_BEFORE_UNESTABLISHED_WHIP";
    fs::write(&out_mp4, sentinel).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                while let Ok(n) = sock.read(&mut tmp).await {
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(at) = buf.windows(4).position(|b| b == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..at]);
                        let content_len = head
                            .lines()
                            .filter_map(|line| line.split_once(':'))
                            .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                            .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if buf.len() >= at + 4 + content_len {
                            break;
                        }
                    }
                }
                let req_line = String::from_utf8_lossy(&buf)
                    .lines()
                    .next()
                    .unwrap_or("")
                    .to_owned();
                if req_line.starts_with("POST ") {
                    let sdp = concat!(
                        "v=0\r\no=- 12345 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n",
                        "a=group:BUNDLE 0\r\na=ice-ufrag:srvufrag\r\na=ice-pwd:srvPassword12345678901234\r\n",
                        "a=fingerprint:sha-256 BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA\r\n",
                        "a=setup:active\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\nc=IN IP4 0.0.0.0\r\n",
                        "a=mid:0\r\na=recvonly\r\na=rtpmap:96 H264/90000\r\n",
                    );
                    let reply = format!(
                        "HTTP/1.1 201 Created\r\nLocation: ./session/1\r\nContent-Type: application/sdp\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{sdp}",
                        sdp.len()
                    );
                    let _ = sock.write_all(reply.as_bytes()).await;
                } else {
                    let _ = sock
                        .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                        .await;
                }
            });
        }
    });

    let whip_url = format!("http://{addr}/webrtc/v1/whip/live/no_ice");
    let mut args = default_pipe_args(
        in_mp4.display().to_string(),
        vec![out_mp4.display().to_string(), whip_url],
    );
    args.out_protocol = Some(ProtocolChoice::Whip);
    args.ice_policy = IcePolicyChoice::UdpOnly;
    let global = GlobalOpts {
        connect_timeout: Duration::from_millis(350),
        idle_timeout: Duration::from_millis(350),
        ..Default::default()
    };

    let err = commands::pipe::execute(global, args)
        .await
        .expect_err("WHIP session without ICE establishment must fail pipeline");
    assert!(
        matches!(
            err,
            ClientError::WebRtc(WebRtcClientError::Timeout(WebRtcTimeout::IceEstablish))
        ),
        "expected WebRtc Timeout(\"ICE establishment\"), got {err:?}"
    );
    assert_eq!(
        fs::read(&out_mp4).unwrap(),
        sentinel,
        "sibling staged recording must NOT be committed when WHIP ICE fails"
    );
    assert_no_temp_files(dir.path());
}

#[tokio::test]
async fn pull_duration_stop_moq_discovery_fetch_cancel_and_overall_timeout_preserve_contracts() {
    use std::time::{Duration, Instant};

    use tokio::net::UdpSocket;
    use yam_client::cli::MoqFetchModeChoice;

    let dir = tempfile::tempdir().unwrap();
    let existing_mp4 = dir.path().join("kept.mp4");
    let existing_flv = dir.path().join("kept.flv");
    let sentinel_mp4 = b"PRE_EXISTING_MP4_ON_PULL_LIMIT_AND_TIMEOUT";
    let sentinel_flv = b"PRE_EXISTING_FLV_ON_PULL_LIMIT_AND_TIMEOUT";
    fs::write(&existing_mp4, sentinel_mp4).unwrap();
    fs::write(&existing_flv, sentinel_flv).unwrap();

    // Hanging TCP server (acts as both stalled RTSP server and stalled MoQ HTTP discovery endpoint).
    let tcp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tcp_addr = tcp_listener.local_addr().unwrap();
    let mut held_sockets = Vec::new();
    tokio::spawn(async move {
        while let Ok((sock, _)) = tcp_listener.accept().await {
            held_sockets.push(sock);
        }
    });

    // Hanging UDP socket (acts as silent MoQ QUIC peer for standalone FETCH).
    let udp_peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let udp_addr = udp_peer.local_addr().unwrap();

    // 1. A duration-limited recording with no media cannot replace an existing file.
    for out_path in [&existing_mp4, &existing_flv] {
        let mut args = default_pull_args(
            format!("rtsp://{tcp_addr}/live/stalled_setup"),
            Some(out_path.clone()),
        );
        args.duration = Some(Duration::from_millis(60));
        let global = GlobalOpts {
            connect_timeout: Duration::from_secs(5),
            ..Default::default()
        };
        let t0 = Instant::now();
        let err = commands::pull::execute(global, args)
            .await
            .expect_err("a requested recording needs at least one sample");
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "limit stop stalled: {:?}",
            t0.elapsed()
        );
        assert!(matches!(err, ClientError::EmptyRecording), "{err:?}");
    }
    assert_eq!(fs::read(&existing_mp4).unwrap(), sentinel_mp4);
    assert_eq!(fs::read(&existing_flv).unwrap(), sentinel_flv);
    assert_no_temp_files(dir.path());

    // 2. MoQ pull stalled in HTTP certificate discovery cancels promptly on `--duration` without stalling 3s!
    {
        let mut args = default_pull_args(format!("https://{udp_addr}/moq/live/cam"), None);
        args.protocol = Some(ProtocolChoice::MoqWt);
        args.duration = Some(Duration::from_millis(60));
        let global = GlobalOpts {
            moq_server_info: Some(format!("http://{tcp_addr}/rest/v1/server-info")),
            connect_timeout: Duration::from_secs(5),
            ..Default::default()
        };
        let t0 = Instant::now();
        let rep = commands::pull::execute(global, args)
            .await
            .expect("MoQ pull discovery cancelled by --duration must return Ok");
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "MoQ pull discovery ignored cancellation and hit 3s join_stoppable timeout: {:?}",
            t0.elapsed()
        );
        assert_eq!(rep.frames_forwarded, 0);
    }

    // 3. MoQ standalone FETCH cancels promptly on `--duration` (bridging `cancel` -> `hard_cancel`)
    //    AND `--timeout` ALWAYS preserves `ClientError::Timeout("overall pull")` even with 0-frame recordings!
    {
        let mut dur_args = default_pull_args(format!("moqt://{udp_addr}/moq/live/cam"), None);
        dur_args.moq.moq_fetch = Some(MoqFetchModeChoice::Standalone);
        dur_args.duration = Some(Duration::from_millis(60));
        let global = GlobalOpts {
            insecure: true,
            connect_timeout: Duration::from_secs(5),
            ..Default::default()
        };
        let t0 = Instant::now();
        let rep = commands::pull::execute(global.clone(), dur_args)
            .await
            .expect("MoQ standalone FETCH stopped by --duration must return Ok");
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "MoQ standalone FETCH stalled on cancellation: {:?}",
            t0.elapsed()
        );
        assert_eq!(rep.frames_forwarded, 0);

        let mut timeout_args = default_pull_args(
            format!("moqt://{udp_addr}/moq/live/cam"),
            Some(existing_flv.clone()),
        );
        timeout_args.moq.moq_fetch = Some(MoqFetchModeChoice::Standalone);
        timeout_args.timeout = Some(Duration::from_millis(60));
        let t1 = Instant::now();
        let err = commands::pull::execute(global, timeout_args)
            .await
            .expect_err("overall --timeout must fail");
        assert!(
            t1.elapsed() < Duration::from_secs(2),
            "MoQ standalone FETCH --timeout teardown stalled: {:?}",
            t1.elapsed()
        );
        assert!(
            matches!(err, ClientError::Timeout("overall pull")),
            "expected Timeout(\"overall pull\"), got {err:?}"
        );
        assert_eq!(fs::read(&existing_flv).unwrap(), sentinel_flv);
        assert_no_temp_files(dir.path());
    }
}
