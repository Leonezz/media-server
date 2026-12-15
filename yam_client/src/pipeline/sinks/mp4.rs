use std::{
    fs::{self, File},
    io::{self, BufWriter, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::Instant,
};

use media_core::MediaFrame;
use mp4_adapter::{
    errors::Mp4AdapterError,
    mux::{Fmp4MuxConfig, Fmp4Muxer, Mp4Muxer},
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    cli::FileOutputFormat,
    errors::{ClientError, ClientResult},
    pipeline::{MediaSinkHandle, SinkReport},
};

/// File writer that defers `File::create` until the first non-empty write so setup failures,
/// cancellations, or 0-frame sessions never leave a corrupt 0-byte `.mp4` / `.m4s` file on disk.
struct LazyFileWriter {
    path: PathBuf,
    inner: Option<BufWriter<File>>,
}

impl LazyFileWriter {
    fn new(path: PathBuf) -> Self {
        Self { path, inner: None }
    }

    fn ensure_open(&mut self) -> io::Result<&mut BufWriter<File>> {
        if self.inner.is_none() {
            let file = File::create(&self.path)?;
            self.inner = Some(BufWriter::new(file));
        }
        Ok(self.inner.as_mut().expect("opened above"))
    }
}

impl Write for LazyFileWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.ensure_open()?.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.inner {
            Some(w) => w.flush(),
            None => Ok(()),
        }
    }
}

impl Seek for LazyFileWriter {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        if self.inner.is_none() && matches!(pos, SeekFrom::Start(0) | SeekFrom::Current(0)) {
            return Ok(0);
        }
        self.ensure_open()?.seek(pos)
    }
}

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
            Some(FileOutputFormat::Flv) => Err(ClientError::InvalidArgument(
                "stdout output '-' only supports streaming 'fmp4'".to_owned(),
            )),
        };
    }

    if let Some(fmt) = explicit {
        return Ok(fmt);
    }

    if let Some(ext) = Path::new(target).extension().and_then(|e| e.to_str()) {
        return match ext.to_ascii_lowercase().as_str() {
            "m4s" | "fmp4" | "cmfv" | "cmfa" => Ok(FileOutputFormat::Fmp4),
            "mp4" | "m4v" | "m4a" | "mov" => Ok(FileOutputFormat::Mp4),
            _ => Ok(FileOutputFormat::Flv),
        };
    }

    Ok(FileOutputFormat::Flv)
}

/// Spawn a standard seekable MP4 file sink (`ftyp` + `mdat` + `moov`).
pub fn spawn_mp4_file_sink(path: PathBuf, cancel: CancellationToken) -> MediaSinkHandle {
    let (tx, mut rx) = mpsc::channel::<MediaFrame>(128);
    let task = tokio::spawn(async move {
        let join = tokio::task::spawn_blocking(move || -> ClientResult<SinkReport> {
            let started = Instant::now();
            let writer = LazyFileWriter::new(path.clone());
            let mut muxer = Mp4Muxer::new(writer);
            let mut frames_consumed = 0u64;
            let mut created_on_disk = false;

            while let Some(frame) = rx.blocking_recv() {
                if matches!(frame, MediaFrame::Video { .. } | MediaFrame::Audio { .. }) {
                    frames_consumed += 1;
                }
                if let Err(err) = muxer.write_frame(&frame) {
                    drop(muxer);
                    if frames_consumed == 0 {
                        let _ = fs::remove_file(&path);
                    }
                    return Err(err.into());
                }
                if frames_consumed > 0 {
                    created_on_disk = true;
                }
            }

            if frames_consumed == 0 {
                drop(muxer);
                if created_on_disk || path.exists() {
                    let _ = fs::remove_file(&path);
                }
                if cancel.is_cancelled() {
                    return Ok(SinkReport {
                        kind: "mp4-file".into(),
                        target: Some(path.display().to_string()),
                        frames_consumed: 0,
                        bytes_sent: 0,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        stats: None,
                        detail: None,
                    });
                }
                return Err(Mp4AdapterError::NoSupportedTracks.into());
            }

            let stats = muxer.finish()?;

            Ok(SinkReport {
                kind: "mp4-file".into(),
                target: Some(path.display().to_string()),
                frames_consumed,
                bytes_sent: stats.bytes_written,
                elapsed_ms: started.elapsed().as_millis() as u64,
                stats: None,
                detail: None,
            })
        });

        match join.await {
            Ok(res) => res,
            Err(err) => Err(ClientError::Encoder(format!(
                "mp4 sink task panicked: {err}"
            ))),
        }
    });

    MediaSinkHandle { tx, task }
}

/// Spawn a non-seekable streaming fMP4 sink targeting either a file or stdout (`"-"`).
pub fn spawn_fmp4_sink(target: String, cancel: CancellationToken) -> MediaSinkHandle {
    let (tx, mut rx) = mpsc::channel::<MediaFrame>(128);
    let task = tokio::spawn(async move {
        let join = tokio::task::spawn_blocking(move || -> ClientResult<SinkReport> {
            let started = Instant::now();
            let is_stdout = target == "-";
            let kind = if is_stdout {
                "fmp4-stdout"
            } else {
                "fmp4-file"
            };
            let writer: Box<dyn Write> = if is_stdout {
                Box::new(BufWriter::new(io::stdout().lock()))
            } else {
                Box::new(LazyFileWriter::new(PathBuf::from(&target)))
            };

            let mut muxer = Fmp4Muxer::new(writer, Fmp4MuxConfig::default());
            let mut frames_consumed = 0u64;

            while let Some(frame) = rx.blocking_recv() {
                if matches!(frame, MediaFrame::Video { .. } | MediaFrame::Audio { .. }) {
                    frames_consumed += 1;
                }
                if let Err(err) = muxer.write_frame(&frame) {
                    drop(muxer);
                    if !is_stdout && frames_consumed == 0 {
                        let _ = fs::remove_file(&target);
                    }
                    return Err(err.into());
                }
            }

            if frames_consumed == 0 {
                drop(muxer);
                if !is_stdout {
                    let _ = fs::remove_file(&target);
                }
                if cancel.is_cancelled() {
                    return Ok(SinkReport {
                        kind: kind.into(),
                        target: Some(target),
                        frames_consumed: 0,
                        bytes_sent: 0,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        stats: None,
                        detail: Some(serde_json::json!({
                            "fragments_written": 0u64
                        })),
                    });
                }
                return Err(Mp4AdapterError::NoSupportedTracks.into());
            }

            let stats = muxer.finish()?;

            Ok(SinkReport {
                kind: kind.into(),
                target: Some(target),
                frames_consumed,
                bytes_sent: stats.bytes_written,
                elapsed_ms: started.elapsed().as_millis() as u64,
                stats: None,
                detail: Some(serde_json::json!({
                    "fragments_written": stats.fragments_written
                })),
            })
        });

        match join.await {
            Ok(res) => res,
            Err(err) => Err(ClientError::Encoder(format!(
                "fmp4 sink task panicked: {err}"
            ))),
        }
    });

    MediaSinkHandle { tx, task }
}

#[cfg(test)]
mod tests {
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
        assert_eq!(
            detect_output_format("/tmp/out.m4s", None).unwrap(),
            FileOutputFormat::Fmp4
        );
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

        let sink_m4s = spawn_fmp4_sink(empty_m4s.display().to_string(), CancellationToken::new());
        drop(sink_m4s.tx);
        assert!(sink_m4s.task.await.unwrap().is_err());
        assert!(!empty_m4s.exists());

        // 2. Explicitly cancelled 0-frame EOF returns Ok(0 frames) and still leaves no 0-byte file on disk.
        let cancel = CancellationToken::new();
        cancel.cancel();
        let sink_mp4_c = spawn_mp4_file_sink(empty_mp4.clone(), cancel.clone());
        drop(sink_mp4_c.tx);
        let rep = sink_mp4_c.task.await.unwrap().unwrap();
        assert_eq!(rep.frames_consumed, 0);
        assert!(!empty_mp4.exists());

        let sink_m4s_c = spawn_fmp4_sink(empty_m4s.display().to_string(), cancel);
        drop(sink_m4s_c.tx);
        let rep2 = sink_m4s_c.task.await.unwrap().unwrap();
        assert_eq!(rep2.frames_consumed, 0);
        assert!(!empty_m4s.exists());
    }

    #[tokio::test]
    async fn mp4_and_fmp4_sinks_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let mp4_path = dir.path().join("capture.mp4");
        let fmp4_path = dir.path().join("capture.m4s");

        let cancel = CancellationToken::new();
        let src = spawn_synthetic_source(SyntheticArgs::default(), cancel.clone()).unwrap();
        let mp4_sink = spawn_mp4_file_sink(mp4_path.clone(), cancel.clone());
        let fmp4_sink = spawn_fmp4_sink(fmp4_path.display().to_string(), cancel.clone());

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
                    video_track_id: None,
                    audio_track_id: None,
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
