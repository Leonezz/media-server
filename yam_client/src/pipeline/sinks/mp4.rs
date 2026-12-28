use std::{
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
    time::Instant,
};

use media_core::MediaFrame;
use mp4_adapter::{
    Mp4FileKind,
    mux::{Fmp4MuxConfig, Fmp4Muxer, Mp4MuxStats, Mp4Muxer},
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    cli::FileOutputFormat,
    errors::{ClientError, ClientResult},
    pipeline::{MediaSinkHandle, SinkCompletion, SinkKind, SinkReport},
};

mod start;

use super::recording::{TrackSelection, spawn_recording};
use start::{RecordingInput, RecordingStats};

/// Resolve the output container format from `target` (`"-"` or file path) and optional explicit `--out-format`.
pub fn detect_output_format(
    target: &str,
    explicit: Option<FileOutputFormat>,
) -> ClientResult<FileOutputFormat> {
    if target == "-" {
        return match explicit {
            None | Some(FileOutputFormat::Fmp4) => Ok(FileOutputFormat::Fmp4),
            Some(FileOutputFormat::Mp4) => Err(ClientError::InvalidArgument(
                "stdout output '-' cannot write standard seekable MP4; use '--out-format fmp4'"
                    .to_owned(),
            )),
            Some(FileOutputFormat::Flv) | Some(FileOutputFormat::Ts) => {
                Err(ClientError::InvalidArgument(
                    "stdout output '-' only supports streaming 'fmp4'".to_owned(),
                ))
            }
        };
    }

    if let Some(fmt) = explicit {
        return Ok(fmt);
    }

    if let Some(ext) = Path::new(target).extension().and_then(|e| e.to_str())
        && ext.eq_ignore_ascii_case("ts")
    {
        return Ok(FileOutputFormat::Ts);
    }

    Ok(
        match Path::new(target)
            .extension()
            .and_then(|e| e.to_str())
            .and_then(Mp4FileKind::from_extension)
        {
            Some(Mp4FileKind::Fragmented) => FileOutputFormat::Fmp4,
            Some(Mp4FileKind::Standard) => FileOutputFormat::Mp4,
            None => FileOutputFormat::Flv,
        },
    )
}

fn finish(
    kind: &str,
    recording: RecordingStats,
    cancel: &CancellationToken,
    finalize: impl FnOnce() -> mp4_adapter::errors::Mp4AdapterResult<Mp4MuxStats>,
) -> ClientResult<SinkReport> {
    let stats = if recording.frames != 0 {
        finalize()?
    } else if cancel.is_cancelled() {
        Mp4MuxStats::default()
    } else {
        return Err(ClientError::EmptyRecording);
    };
    let mut detail = serde_json::json!({
        "video_samples": stats.video_frames,
        "audio_samples": stats.audio_frames,
        "first_video_pts_ns": recording.first_video_pts_ns,
        "skipped_video_samples": recording.skipped_video,
        "skipped_audio_samples": recording.skipped_audio,
        "unreferenced_video_config": recording.unreferenced_video_config,
    });
    if let Some(tracks) = recording.negotiated {
        detail["negotiated_tracks"] = serde_json::json!({
            "audio": tracks.audio,
            "video": tracks.video,
        });
        detail["partial"] = ((tracks.audio && stats.audio_frames == 0)
            || (tracks.video && stats.video_frames == 0))
            .into();
    }
    if kind != "mp4-file" {
        detail["fragments_written"] = stats.fragments_written.into();
    }
    Ok(SinkReport {
        kind: kind.into(),
        frames_consumed: stats.video_frames + stats.audio_frames,
        bytes_sent: stats.bytes_written,
        detail: Some(detail),
        ..Default::default()
    })
}

pub fn spawn_mp4_file_sink(path: PathBuf, cancel: CancellationToken) -> MediaSinkHandle {
    spawn_movie_sink(path, FileOutputFormat::Mp4, cancel, None)
}

fn write_fmp4(
    writer: &mut impl Write,
    rx: mpsc::Receiver<MediaFrame>,
    cancel: &CancellationToken,
    kind: &str,
    selection: TrackSelection,
) -> ClientResult<SinkReport> {
    let input = RecordingInput::open(rx, selection);
    let mut muxer = Fmp4Muxer::new(writer, Fmp4MuxConfig::default());
    if input.tracks.is_some_and(|t| t.audio) {
        muxer = muxer.with_expected_audio();
    }
    let frames = input.write_frames(cancel, |frame| muxer.write_frame(frame))?;
    finish(kind, frames, cancel, || muxer.finish())
}

pub fn spawn_fmp4_sink(path: PathBuf, cancel: CancellationToken) -> MediaSinkHandle {
    spawn_movie_sink(path, FileOutputFormat::Fmp4, cancel, None)
}

pub(super) fn spawn_movie_sink(
    path: PathBuf,
    format: FileOutputFormat,
    cancel: CancellationToken,
    selection: TrackSelection,
) -> MediaSinkHandle {
    if format == FileOutputFormat::Mp4 {
        return spawn_recording(path, cancel, move |stage, rx, stop| {
            let mut muxer = Mp4Muxer::new(stage.writer()?);
            let frames = RecordingInput::open(rx, selection)
                .write_frames(&stop, |frame| muxer.write_frame(frame))?;
            finish("mp4-file", frames, &stop, || muxer.finish())
        });
    }
    debug_assert_eq!(format, FileOutputFormat::Fmp4);
    if path != Path::new("-") {
        return spawn_recording(path, cancel, move |stage, rx, stop| {
            write_fmp4(stage.writer()?, rx, &stop, "fmp4-file", selection)
        });
    }
    let (tx, rx) = mpsc::channel(128);
    let stop = cancel.child_token();
    let worker_stop = stop.clone();
    let task = tokio::task::spawn_blocking(move || {
        let started = Instant::now();
        let mut stdout = BufWriter::new(io::stdout().lock());
        let mut report = write_fmp4(&mut stdout, rx, &worker_stop, "fmp4-stdout", selection)?;
        stdout.flush()?;
        report.target = Some("-".into());
        report.elapsed_ms = started.elapsed().as_millis() as u64;
        Ok(SinkCompletion::Complete(report))
    });
    MediaSinkHandle {
        tx,
        task,
        kind: SinkKind::Streamed { stop },
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    impl SinkCompletion {
        fn complete(self) -> SinkReport {
            let SinkCompletion::Complete(report) = self else {
                panic!("an empty recording cannot be prepared");
            };
            report
        }
    }
    use tokio_util::sync::CancellationToken;

    use crate::{
        cli::{PaceMode, SyntheticArgs},
        pipeline::{
            sinks::stats::spawn_stats_sink,
            sources::{
                mp4::{Mp4SourceConfig, spawn_mp4_source},
                synthetic::spawn_synthetic_source,
            },
        },
    };

    use super::*;

    #[test]
    fn detects_output_container_formats() {
        assert_eq!(
            detect_output_format("/tmp/out.flv", None).unwrap(),
            FileOutputFormat::Flv
        );
        assert_eq!(
            detect_output_format("/tmp/out.mp4", None).unwrap(),
            FileOutputFormat::Mp4
        );
        for ext in ["m4s", "fmp4", "cmfv", "cmfa", "CMFS", "cmf"] {
            let path = format!("/tmp/out.{ext}");
            assert!(crate::pipeline::sources::mp4::is_mp4_file_path(&path));
            assert_eq!(
                detect_output_format(&path, None).unwrap(),
                FileOutputFormat::Fmp4
            );
        }
        assert_eq!(
            detect_output_format("/tmp/out.bin", Some(FileOutputFormat::Fmp4)).unwrap(),
            FileOutputFormat::Fmp4
        );
        assert_eq!(
            detect_output_format("-", None).unwrap(),
            FileOutputFormat::Fmp4
        );
        assert!(detect_output_format("-", Some(FileOutputFormat::Mp4)).is_err());
        assert!(detect_output_format("-", Some(FileOutputFormat::Flv)).is_err());
    }

    #[tokio::test]
    async fn mp4_and_fmp4_sinks_do_not_create_empty_files_on_zero_frames() {
        let dir = tempfile::tempdir().unwrap();
        let empty_mp4 = dir.path().join("empty.mp4");
        let empty_m4s = dir.path().join("empty.m4s");

        // 1. Uncancelled 0-frame EOF returns error and leaves no 0-byte file on disk.
        let sink_mp4 = spawn_mp4_file_sink(empty_mp4.clone(), CancellationToken::new());
        drop(sink_mp4.tx);
        assert!(sink_mp4.task.await.unwrap().is_err());
        assert!(!empty_mp4.exists());

        let sink_m4s = spawn_fmp4_sink(empty_m4s.clone(), CancellationToken::new());
        drop(sink_m4s.tx);
        assert!(sink_m4s.task.await.unwrap().is_err());
        assert!(!empty_m4s.exists());

        // 2. Explicitly cancelled 0-frame EOF returns Ok(0 frames) and still leaves no 0-byte file on disk.
        let cancel = CancellationToken::new();
        cancel.cancel();
        let sink_mp4_c = spawn_mp4_file_sink(empty_mp4.clone(), cancel.clone());
        drop(sink_mp4_c.tx);
        let rep = sink_mp4_c.task.await.unwrap().unwrap();
        assert_eq!(rep.complete().frames_consumed, 0);
        assert!(!empty_mp4.exists());

        let sink_m4s_c = spawn_fmp4_sink(empty_m4s.clone(), cancel);
        drop(sink_m4s_c.tx);
        let rep2 = sink_m4s_c.task.await.unwrap().unwrap();
        assert_eq!(rep2.complete().frames_consumed, 0);
        assert!(!empty_m4s.exists());
    }

    fn assert_no_temp_files(dir: &Path) {
        for entry in fs::read_dir(dir).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(
                !name.contains(".yams-tmp-"),
                "leftover temporary file found: {name}"
            );
        }
    }

    fn invalid_video_config_frame() -> MediaFrame {
        use codec_common::video::{VideoConfig, Vp8VideoConfig};
        MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::Vp8(Vp8VideoConfig {
                width: None,
                height: None,
                ..Default::default()
            })),
            layer_id: None,
        }
    }

    #[tokio::test]
    async fn mp4_and_fmp4_sinks_preserve_pre_existing_files_on_failure_and_cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let existing_bytes = b"existing recording bytes";
        let mp4_path = dir.path().join("existing.mp4");
        let m4s_path = dir.path().join("existing.m4s");
        fs::write(&mp4_path, existing_bytes).unwrap();
        fs::write(&m4s_path, existing_bytes).unwrap();

        // 1. 404 / empty-stream failure (0 frames, uncancelled).
        let sink = spawn_mp4_file_sink(mp4_path.clone(), CancellationToken::new());
        drop(sink.tx);
        assert!(sink.task.await.unwrap().is_err());
        assert_eq!(fs::read(&mp4_path).unwrap(), existing_bytes);
        assert_no_temp_files(dir.path());

        let sink = spawn_fmp4_sink(m4s_path.clone(), CancellationToken::new());
        drop(sink.tx);
        assert!(sink.task.await.unwrap().is_err());
        assert_eq!(fs::read(&m4s_path).unwrap(), existing_bytes);
        assert_no_temp_files(dir.path());

        // 2. Zero-frame cancellation.
        let cancel = CancellationToken::new();
        cancel.cancel();
        let sink = spawn_mp4_file_sink(mp4_path.clone(), cancel.clone());
        drop(sink.tx);
        assert_eq!(
            sink.task.await.unwrap().unwrap().complete().frames_consumed,
            0
        );
        assert_eq!(fs::read(&mp4_path).unwrap(), existing_bytes);
        assert_no_temp_files(dir.path());

        let sink = spawn_fmp4_sink(m4s_path.clone(), cancel);
        drop(sink.tx);
        assert_eq!(
            sink.task.await.unwrap().unwrap().complete().frames_consumed,
            0
        );
        assert_eq!(fs::read(&m4s_path).unwrap(), existing_bytes);
        assert_no_temp_files(dir.path());

        // 3. Invalid/unsupported config failure (both before any media frame and after writing frames).
        let sink = spawn_mp4_file_sink(mp4_path.clone(), CancellationToken::new());
        let _ = sink.tx.send(invalid_video_config_frame()).await;
        drop(sink.tx);
        assert!(sink.task.await.unwrap().is_err());
        assert_eq!(fs::read(&mp4_path).unwrap(), existing_bytes);
        assert_no_temp_files(dir.path());

        let sink = spawn_fmp4_sink(m4s_path.clone(), CancellationToken::new());
        let _ = sink.tx.send(invalid_video_config_frame()).await;
        drop(sink.tx);
        assert!(sink.task.await.unwrap().is_err());
        assert_eq!(fs::read(&m4s_path).unwrap(), existing_bytes);
        assert_no_temp_files(dir.path());

        // Also test failure AFTER temp file has already received muxed bytes (mid-stream bad config).
        let cancel_src = CancellationToken::new();
        let mut src = spawn_synthetic_source(SyntheticArgs::default(), cancel_src.clone()).unwrap();
        let sink_mp4 = spawn_mp4_file_sink(mp4_path.clone(), CancellationToken::new());
        let sink_m4s = spawn_fmp4_sink(m4s_path.clone(), CancellationToken::new());
        for _ in 0..6 {
            let f = src.rx.recv().await.unwrap();
            sink_mp4.tx.send(f.clone()).await.unwrap();
            sink_m4s.tx.send(f).await.unwrap();
        }
        cancel_src.cancel();
        let _ = sink_mp4.tx.send(invalid_video_config_frame()).await;
        let _ = sink_m4s.tx.send(invalid_video_config_frame()).await;
        drop(sink_mp4.tx);
        drop(sink_m4s.tx);
        assert!(sink_mp4.task.await.unwrap().is_err());
        assert!(sink_m4s.task.await.unwrap().is_err());
        assert_eq!(fs::read(&mp4_path).unwrap(), existing_bytes);
        assert_eq!(fs::read(&m4s_path).unwrap(), existing_bytes);
        assert_no_temp_files(dir.path());
    }

    #[tokio::test]
    async fn mp4_and_fmp4_sinks_leave_no_file_or_temp_on_fresh_target_failures() {
        let dir = tempfile::tempdir().unwrap();
        let fresh_mp4 = dir.path().join("fresh.mp4");
        let fresh_m4s = dir.path().join("fresh.m4s");

        // Invalid config on fresh targets leaves neither target nor `.yams-tmp-*`.
        let sink = spawn_mp4_file_sink(fresh_mp4.clone(), CancellationToken::new());
        let _ = sink.tx.send(invalid_video_config_frame()).await;
        drop(sink.tx);
        assert!(sink.task.await.unwrap().is_err());
        assert!(!fresh_mp4.exists());
        assert_no_temp_files(dir.path());

        let sink = spawn_fmp4_sink(fresh_m4s.clone(), CancellationToken::new());
        let _ = sink.tx.send(invalid_video_config_frame()).await;
        drop(sink.tx);
        assert!(sink.task.await.unwrap().is_err());
        assert!(!fresh_m4s.exists());
        assert_no_temp_files(dir.path());
    }

    #[tokio::test]
    async fn mp4_and_fmp4_sinks_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let mp4_path = dir.path().join("capture.mp4");
        let fmp4_path = dir.path().join("capture.m4s");

        let cancel = CancellationToken::new();
        let src = spawn_synthetic_source(SyntheticArgs::default(), cancel.clone()).unwrap();
        let mp4_sink = spawn_mp4_file_sink(mp4_path.clone(), cancel.clone());
        let fmp4_sink = spawn_fmp4_sink(fmp4_path.clone(), cancel.clone());

        let report = crate::pipeline::run_fanout_pump(
            src,
            vec![mp4_sink, fmp4_sink],
            Some(std::time::Duration::from_millis(450)),
            None,
            cancel,
        )
        .await
        .unwrap();
        assert_eq!(report.sinks[0].kind, "mp4-file");
        assert!(report.sinks[0].frames_consumed > 0);
        assert!(report.sinks[0].bytes_sent > 0);
        assert_eq!(report.sinks[1].kind, "fmp4-file");
        assert!(report.sinks[1].frames_consumed > 0);
        assert!(report.sinks[1].bytes_sent > 0);

        for file_path in [mp4_path, fmp4_path] {
            let cancel_read = CancellationToken::new();
            let src_read = spawn_mp4_source(
                Mp4SourceConfig {
                    input: file_path.display().to_string(),
                    loop_input: false,
                    pace: PaceMode::Asap,
                    video_track: None,
                    audio_track: None,
                    cenc_keys: Default::default(),
                    include_subtitles: false,
                },
                cancel_read.clone(),
            )
            .unwrap();
            let stats = spawn_stats_sink("stats");
            let read_rep =
                crate::pipeline::run_fanout_pump(src_read, vec![stats], None, None, cancel_read)
                    .await
                    .unwrap();
            let snap = read_rep.sinks[0].stats.as_ref().unwrap();
            assert_eq!(snap.video_codec.as_deref(), Some("H264"));
            assert_eq!(snap.audio_codec.as_deref(), Some("OPUS"));
            assert!(snap.video_frames > 0);
            assert!(snap.audio_frames > 0);
        }
    }
}
