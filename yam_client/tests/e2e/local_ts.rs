use std::{fs, path::Path, time::Duration};

use clap::Parser;
use codec_common::video::VideoFrameUnit;
use media_core::MediaFrame;
use mpegts_adapter::{CcDiscontinuityPolicy, MpegTsDemuxConfig, MpegTsStreamDemuxEngine};
use tokio::time::timeout;
use yam_client::{
    cli::{ClientCli, Command},
    commands,
    errors::ClientResult,
    pipeline::{PipelineReport, sinks::stats::evaluate_assertions},
};

use super::{TestServer, vtm_transport};

// codec/vvc/tests/vvenc-b.vvc via the temporal plan in
// adapters/mpegts/tests/vvc_temporal_mux.rs. 24 fps across the 33-bit wrap,
// PIDs 0x100 / 0x2ab / 0x123, PTS = (POC + 8) * 3750. Interleave silent
// 48 kHz AAC every 1920 ticks before each picture. Two pictures await EOF.
const VVENC: &[u8] = include_bytes!("vvenc-b-aac.ts.bin");

async fn pipe(input: &Path, output: &Path, options: &[&str]) -> ClientResult<PipelineReport> {
    let cli = ClientCli::try_parse_from(
        [
            "yam_client",
            "pipe",
            "-i",
            input.to_str().unwrap(),
            "-o",
            output.to_str().unwrap(),
            "-o",
            "stats",
            "--pace",
            "asap",
        ]
        .into_iter()
        .chain(options.iter().copied()),
    )
    .unwrap();
    let Command::Pipe(args) = cli.command else {
        unreachable!()
    };
    commands::pipe::execute(cli.global, args).await
}

fn read_ts(bytes: &[u8]) -> Vec<MediaFrame> {
    let mut demux = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig {
        cc_policy: CcDiscontinuityPolicy::Fail,
        resync_on_sync_loss: false,
        strict_eof: true,
        ..Default::default()
    });
    let mut frames = Vec::new();
    for chunk in bytes.chunks(113) {
        demux.push_bytes(chunk, &mut frames).unwrap();
    }
    demux.finish_eof(&mut frames).unwrap();
    frames
}

fn samples(frames: &[MediaFrame], video: bool) -> Vec<&MediaFrame> {
    frames
        .iter()
        .filter(|f| !f.is_sequence_header() && f.is_video() == video)
        .collect()
}

#[tokio::test]
async fn three_temporal_pids_and_aac_remux_through_eof_without_retiming() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("fixture.TS");
    let output = dir.path().join("result.ts");
    fs::write(&input, VVENC).unwrap();
    let report = pipe(&input, &output, &[]).await.unwrap();
    assert_eq!(report.source.kind, "ts");
    assert_eq!(report.source.bytes_received, Some(VVENC.len() as u64));
    assert_eq!(report.source.frames_emitted, 34);
    assert_eq!(report.sinks[0].frames_consumed, 34);
    let stats = report.sinks[1].stats.as_ref().unwrap();
    assert_eq!(stats.video_codec.as_deref(), Some("VVC"));
    assert_eq!((stats.video_config_count, stats.video_frames), (1, 12));
    assert_eq!((stats.audio_config_count, stats.audio_frames), (1, 22));
    let original = read_ts(VVENC);
    let recorded = read_ts(&fs::read(output).unwrap());
    for video in [true, false] {
        let a = samples(&original, video);
        let b = samples(&recorded, video);
        assert_eq!(a.len(), if video { 12 } else { 22 });
        assert_eq!(a.len(), b.len());
        for (source, target) in a.into_iter().zip(b) {
            assert_eq!(
                source.get_decode_timestamp_ns(),
                target.get_decode_timestamp_ns()
            );
            assert_eq!(
                source.get_presentation_timestamp_ns(),
                target.get_presentation_timestamp_ns()
            );
            match (source, target) {
                (
                    MediaFrame::Video {
                        payload: VideoFrameUnit::Vvc { unit: a },
                        ..
                    },
                    MediaFrame::Video {
                        payload: VideoFrameUnit::Vvc { unit: b },
                        ..
                    },
                ) => assert_eq!(a, b),
                (MediaFrame::Audio { payload: a, .. }, MediaFrame::Audio { payload: b, .. }) => {
                    assert_eq!(a, b)
                }
                _ => panic!("expected VVC or AAC"),
            }
        }
    }
}

#[tokio::test]
async fn explicit_input_wins_and_file_loops_use_the_last_vfr_interval() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("fixture.flv");
    let output = dir.path().join("loop.ts");
    fs::write(&input, vtm_transport(&[0, 40, 100, 150]).0).unwrap();
    let report = pipe(
        &input,
        &output,
        &["--in-format", "ts", "--loop", "--max-frames", "8"],
    )
    .await
    .unwrap();
    assert_eq!(report.frames_forwarded, 8);
    let frames = read_ts(&fs::read(output).unwrap());
    let times: Vec<_> = samples(&frames, true)
        .into_iter()
        .map(|f| f.get_decode_timestamp_ns() / 1_000_000)
        .collect();
    assert_eq!(times, [0, 40, 100, 150, 200, 240, 300, 350]);
}

#[tokio::test]
async fn bad_input_or_incompatible_recordings_do_not_replace_existing_files() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.ts");
    let output = dir.path().join("keep.ts");
    fs::write(&output, b"original").unwrap();
    for bytes in [
        b"".as_slice(),
        &VVENC[..VVENC.len() - 1],
        b"not a transport stream",
    ] {
        fs::write(&input, bytes).unwrap();
        assert!(pipe(&input, &output, &[]).await.is_err());
        assert_eq!(fs::read(&output).unwrap(), b"original");
    }
    fs::write(&input, VVENC).unwrap();
    for options in [
        ["--in-format", "flv"],
        ["--video-track", "1"],
        ["--audio-track", "2"],
    ] {
        assert!(pipe(&input, &output, &options).await.is_err());
        assert_eq!(fs::read(&output).unwrap(), b"original");
    }
    assert!(
        pipe(Path::new("-"), &output, &["--in-format", "ts", "--loop"])
            .await
            .is_err()
    );
    assert!(pipe(&input, &input, &[]).await.is_err());
    assert_eq!(fs::read(&input).unwrap(), VVENC);
    for (name, mode) in [
        ("keep.flv", "standard"),
        ("keep.flv", "enhanced"),
        ("keep.mp4", "enhanced"),
    ] {
        let output = dir.path().join(name);
        fs::write(&output, b"original").unwrap();
        assert!(pipe(&input, &output, &["--flv-mode", mode]).await.is_err());
        assert_eq!(fs::read(&output).unwrap(), b"original");
    }
}

#[tokio::test]
async fn vtm_file_push_reaches_an_rtsp_player() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("video.bin");
    fs::write(&input, vtm_transport(&[0, 40, 80, 120]).0).unwrap();
    verify_rtsp_push(&input, "ts", &[]).await;
}

pub(super) async fn verify_rtsp_push(input: &Path, source: &str, clock: &[&str]) {
    let srv = TestServer::start().await;
    let url = format!("rtsp://127.0.0.1:{}/live/local", srv.rtsp_port);
    let cli = ClientCli::try_parse_from(
        [
            "yam_client",
            "push",
            &url,
            "--source",
            source,
            "--input",
            input.to_str().unwrap(),
            "--loop",
            "--duration",
            "3s",
        ]
        .into_iter()
        .chain(clock.iter().copied()),
    )
    .unwrap();
    let Command::Push(push) = cli.command else {
        unreachable!()
    };
    let watch = async {
        srv.wait_stream_active("local").await;
        let cli = ClientCli::try_parse_from([
            "yam_client",
            "pull",
            &format!("{url}?replayGops=1"),
            "--max-frames",
            "2",
            "--expect-video",
            "vvc",
            "--min-video-frames",
            "2",
        ])
        .unwrap();
        let Command::Pull(play) = cli.command else {
            unreachable!()
        };
        let assertions = play.assertions.clone();
        let received = commands::pull::execute(cli.global, *play).await.unwrap();
        evaluate_assertions(received.sinks[0].stats.as_ref().unwrap(), &assertions).unwrap();
    };
    let (sent, ()) = timeout(Duration::from_secs(12), async {
        tokio::join!(commands::push::execute(cli.global, push), watch)
    })
    .await
    .unwrap();
    srv.shutdown().await;
    let sent = sent.unwrap();
    assert_eq!(sent.source.kind, source);
    assert_eq!(sent.sinks[0].kind, "rtsp-push");
    assert!(sent.sinks[0].frames_consumed > 4);
}

#[tokio::test]
async fn a_video_only_program_can_add_audio_without_losing_pictures() {
    use mpegts_adapter::MpegTsMuxer;
    let mut frames = read_ts(VVENC);
    frames.sort_by_key(|f| (f.get_decode_timestamp_ns(), f.is_audio()));
    let mut mux = MpegTsMuxer::new(Default::default()).unwrap();
    let mut source = bytes::BytesMut::new();
    let audio = frames
        .iter()
        .find(|f| matches!(f, MediaFrame::AudioConfig { .. }))
        .unwrap();
    let mut sent = 0;
    for frame in &frames {
        if frame.is_audio() {
            if frame.is_sequence_header() || frame.get_decode_timestamp_ns() < 120_000_000 {
                continue;
            }
            if sent == 0 {
                mux.push_frame(audio, &mut source).unwrap();
            }
            sent += 1;
        }
        mux.push_frame(frame, &mut source).unwrap();
    }
    assert_eq!(sent, 16);
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("late.ts");
    let output = dir.path().join("joined.ts");
    fs::write(&input, source).unwrap();
    let report = pipe(&input, &output, &[]).await.unwrap();
    assert_eq!(report.sinks[0].frames_consumed, 28);
    let recorded = read_ts(&fs::read(output).unwrap());
    assert_eq!(samples(&recorded, true).len(), 12);
    assert_eq!(samples(&recorded, false).len(), sent);
}
