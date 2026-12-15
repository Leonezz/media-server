use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufWriter, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};

use media_core::MediaFrame;
use mp4_adapter::{
    errors::Mp4AdapterError,
    mux::{Fmp4MuxConfig, Fmp4Muxer, Mp4Muxer},
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::{
    cli::FileOutputFormat,
    errors::{ClientError, ClientResult},
    pipeline::{MediaSinkHandle, SinkCommit, SinkReport, SinkTwoPhase},
};

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Exclusive temporary output file (`OpenOptions::create_new(true)`) in the same parent directory
/// as `target_path`. Never touches `target_path` until [`Self::commit`] atomically renames the
/// flushed & synced temporary file into place; on drop before commit, removes only `self.temp_path`.
pub(crate) struct TempOutputFile {
    target_path: PathBuf,
    temp_path: Option<PathBuf>,
    inner: Option<BufWriter<File>>,
    committed: bool,
}

impl TempOutputFile {
    pub(crate) fn new(target_path: PathBuf) -> Self {
        Self {
            target_path,
            temp_path: None,
            inner: None,
            committed: false,
        }
    }

    fn ensure_open(&mut self) -> io::Result<&mut BufWriter<File>> {
        if self.inner.is_none() {
            let file_name = self
                .target_path
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|n| !n.is_empty())
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("invalid output file path '{}'", self.target_path.display()),
                    )
                })?;
            let parent = match self.target_path.parent() {
                Some(p) if !p.as_os_str().is_empty() => p,
                _ => Path::new("."),
            };
            let pid = std::process::id();
            let mut opened = None;
            for _ in 0..64 {
                let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
                let candidate = parent.join(format!(".{file_name}.yams-tmp-{pid}-{seq}"));
                match OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create_new(true)
                    .open(&candidate)
                {
                    Ok(file) => {
                        opened = Some((candidate, file));
                        break;
                    }
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(err) => return Err(err),
                }
            }
            let (temp_path, file) = opened.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "exhausted retries creating exclusive temporary output file",
                )
            })?;
            self.temp_path = Some(temp_path);
            self.inner = Some(BufWriter::new(file));
        }
        Ok(self.inner.as_mut().expect("opened above"))
    }

    /// Flush and `sync_all` the temporary output file on disk without touching `self.target_path`.
    pub(crate) fn prepare(&mut self) -> io::Result<()> {
        let writer = self.inner.take().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "cannot prepare uninitialized temporary output file",
            )
        })?;
        let file = writer.into_inner().map_err(|err| err.into_error())?;
        file.sync_all()?;
        drop(file);
        Ok(())
    }

    /// Atomically replace `self.target_path` with the already-prepared temporary file.
    pub(crate) fn publish(&mut self) -> io::Result<()> {
        if self.inner.is_some() {
            self.prepare()?;
        }
        let temp_path = self.temp_path.as_ref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "cannot publish uninitialized temporary output file",
            )
        })?;
        fs::rename(temp_path, &self.target_path)?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for TempOutputFile {
    fn drop(&mut self) {
        drop(self.inner.take());
        if !self.committed
            && let Some(ref temp_path) = self.temp_path
        {
            let _ = fs::remove_file(temp_path);
        }
    }
}

impl Write for TempOutputFile {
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

impl Seek for TempOutputFile {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        if self.inner.is_none() && matches!(pos, SeekFrom::Start(0) | SeekFrom::Current(0)) {
            return Ok(0);
        }
        self.ensure_open()?.seek(pos)
    }
}

enum Fmp4SinkWriter {
    Stdout(BufWriter<io::Stdout>),
    File(TempOutputFile),
}

impl Fmp4SinkWriter {
    pub(crate) fn prepare(&mut self) -> io::Result<()> {
        match self {
            Self::Stdout(w) => w.flush(),
            Self::File(f) => f.prepare(),
        }
    }

    pub(crate) fn publish(&mut self) -> io::Result<()> {
        match self {
            Self::Stdout(w) => w.flush(),
            Self::File(f) => f.publish(),
        }
    }
}

impl Write for Fmp4SinkWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Stdout(w) => w.write(buf),
            Self::File(f) => f.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Stdout(w) => w.flush(),
            Self::File(f) => f.flush(),
        }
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
///
/// The temporary output file is only finalized and atomically renamed into `path` when the
/// pipeline sends [`SinkCommit::Publish`] after verifying upstream completion.
pub fn spawn_mp4_file_sink(path: PathBuf, cancel: CancellationToken) -> MediaSinkHandle {
    let (tx, mut rx) = mpsc::channel::<MediaFrame>(128);
    let (prepared_tx, prepared_rx) = oneshot::channel::<bool>();
    let (commit_tx, commit_rx) = oneshot::channel::<SinkCommit>();
    let task = tokio::spawn(async move {
        let join = tokio::task::spawn_blocking(move || -> ClientResult<SinkReport> {
            let started = Instant::now();
            let mut temp_output = TempOutputFile::new(path.clone());
            let mut muxer = Mp4Muxer::new(&mut temp_output);
            let mut frames_consumed = 0u64;

            while let Some(frame) = rx.blocking_recv() {
                if matches!(frame, MediaFrame::Video { .. } | MediaFrame::Audio { .. }) {
                    frames_consumed += 1;
                }
                muxer.write_frame(&frame)?;
            }

            if frames_consumed == 0 {
                if cancel.is_cancelled() {
                    let _ = prepared_tx.send(false);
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
                let _ = prepared_tx.send(false);
                return Err(Mp4AdapterError::NoSupportedTracks.into());
            }

            // Phase 1: finalize MP4 sample tables (`moov`) and `sync_all` on `.yams-tmp-*`
            // without touching the target path yet.
            let stats = muxer.finish()?;
            temp_output.prepare()?;
            let _ = prepared_tx.send(true);

            // Phase 2: wait for coordinator decision after all sibling sinks have finished.
            if !matches!(commit_rx.blocking_recv(), Ok(SinkCommit::Publish)) {
                drop(temp_output);
                return Ok(SinkReport {
                    kind: "mp4-file".into(),
                    target: Some(path.display().to_string()),
                    frames_consumed,
                    bytes_sent: 0,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    stats: None,
                    detail: None,
                });
            }

            temp_output.publish()?;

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

    MediaSinkHandle {
        tx,
        two_phase: Some(SinkTwoPhase {
            prepared_rx,
            commit_tx,
        }),
        task,
    }
}

/// Spawn a non-seekable streaming fMP4 sink targeting either a file or stdout (`"-"`).
pub fn spawn_fmp4_sink(target: String, cancel: CancellationToken) -> MediaSinkHandle {
    let (tx, mut rx) = mpsc::channel::<MediaFrame>(128);
    let is_stdout = target == "-";
    let (two_phase, worker_two_phase) = if is_stdout {
        (None, None)
    } else {
        let (p_tx, p_rx) = oneshot::channel::<bool>();
        let (c_tx, c_rx) = oneshot::channel::<SinkCommit>();
        (
            Some(SinkTwoPhase {
                prepared_rx: p_rx,
                commit_tx: c_tx,
            }),
            Some((p_tx, c_rx)),
        )
    };
    let task = tokio::spawn(async move {
        let join = tokio::task::spawn_blocking(move || -> ClientResult<SinkReport> {
            let started = Instant::now();
            let kind = if is_stdout {
                "fmp4-stdout"
            } else {
                "fmp4-file"
            };
            let mut writer = if is_stdout {
                Fmp4SinkWriter::Stdout(BufWriter::new(io::stdout()))
            } else {
                Fmp4SinkWriter::File(TempOutputFile::new(PathBuf::from(&target)))
            };

            let mut muxer = Fmp4Muxer::new(&mut writer, Fmp4MuxConfig::default());
            let mut frames_consumed = 0u64;

            while let Some(frame) = rx.blocking_recv() {
                if matches!(frame, MediaFrame::Video { .. } | MediaFrame::Audio { .. }) {
                    frames_consumed += 1;
                }
                muxer.write_frame(&frame)?;
            }

            if frames_consumed == 0 {
                if let Some((p_tx, _)) = worker_two_phase {
                    let _ = p_tx.send(false);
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
            writer.prepare()?;

            if let Some((p_tx, c_rx)) = worker_two_phase {
                let _ = p_tx.send(true);
                if !matches!(c_rx.blocking_recv(), Ok(SinkCommit::Publish)) {
                    drop(writer);
                    return Ok(SinkReport {
                        kind: kind.into(),
                        target: Some(target),
                        frames_consumed,
                        bytes_sent: 0,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        stats: None,
                        detail: Some(serde_json::json!({
                            "fragments_written": 0u64
                        })),
                    });
                }
            }

            writer.publish()?;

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

    MediaSinkHandle {
        tx,
        two_phase,
        task,
    }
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

        let sink = spawn_fmp4_sink(m4s_path.display().to_string(), CancellationToken::new());
        drop(sink.tx);
        assert!(sink.task.await.unwrap().is_err());
        assert_eq!(fs::read(&m4s_path).unwrap(), existing_bytes);
        assert_no_temp_files(dir.path());

        // 2. Zero-frame cancellation.
        let cancel = CancellationToken::new();
        cancel.cancel();
        let sink = spawn_mp4_file_sink(mp4_path.clone(), cancel.clone());
        drop(sink.tx);
        assert_eq!(sink.task.await.unwrap().unwrap().frames_consumed, 0);
        assert_eq!(fs::read(&mp4_path).unwrap(), existing_bytes);
        assert_no_temp_files(dir.path());

        let sink = spawn_fmp4_sink(m4s_path.display().to_string(), cancel);
        drop(sink.tx);
        assert_eq!(sink.task.await.unwrap().unwrap().frames_consumed, 0);
        assert_eq!(fs::read(&m4s_path).unwrap(), existing_bytes);
        assert_no_temp_files(dir.path());

        // 3. Invalid/unsupported config failure (both before any media frame and after writing frames).
        let sink = spawn_mp4_file_sink(mp4_path.clone(), CancellationToken::new());
        let _ = sink.tx.send(invalid_video_config_frame()).await;
        drop(sink.tx);
        assert!(sink.task.await.unwrap().is_err());
        assert_eq!(fs::read(&mp4_path).unwrap(), existing_bytes);
        assert_no_temp_files(dir.path());

        let sink = spawn_fmp4_sink(m4s_path.display().to_string(), CancellationToken::new());
        let _ = sink.tx.send(invalid_video_config_frame()).await;
        drop(sink.tx);
        assert!(sink.task.await.unwrap().is_err());
        assert_eq!(fs::read(&m4s_path).unwrap(), existing_bytes);
        assert_no_temp_files(dir.path());

        // Also test failure AFTER temp file has already received muxed bytes (mid-stream bad config).
        let cancel_src = CancellationToken::new();
        let mut src = spawn_synthetic_source(SyntheticArgs::default(), cancel_src.clone()).unwrap();
        let sink_mp4 = spawn_mp4_file_sink(mp4_path.clone(), CancellationToken::new());
        let sink_m4s = spawn_fmp4_sink(m4s_path.display().to_string(), CancellationToken::new());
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

        let sink = spawn_fmp4_sink(fresh_m4s.display().to_string(), CancellationToken::new());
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
