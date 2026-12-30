//! Local recording ownership. Only the pump can publish a finished recording.
use std::{
    collections::HashSet,
    fs,
    io::{self, BufWriter},
    path::{Path, PathBuf},
    time::Instant,
};

use client_utils::sink::PlaybackTracks;
use media_core::MediaFrame;
use same_file::Handle;
use tempfile::{NamedTempFile, TempDir, TempPath};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    cli::{FileOutputFormat, FlvOutputMode},
    errors::{ClientError, ClientResult, RollbackFailure},
    pipeline::{
        MediaSinkHandle, SinkCompletion, SinkKind, SinkReport,
        output::{RecordingFrames, recording_channel},
    },
    tap::PreparedTap,
};

use super::{
    flv::spawn_selected_flv,
    mp4::{detect_output_format, spawn_movie_sink},
    ts::spawn_ts_file_sink,
};

pub(super) type TrackSelection = Option<watch::Receiver<Option<PlaybackTracks>>>;

/// Negotiation (including a transport fallback) precedes the first frame.
/// Freeze one selection for the whole output, never an early watcher value.
pub(super) fn recording_start(
    rx: &mut RecordingFrames,
    selection: TrackSelection,
) -> (Option<ClientResult<MediaFrame>>, Option<PlaybackTracks>) {
    let first = rx.next();
    let tracks = selection.and_then(|rx| *rx.borrow());
    (first, tracks)
}

pub(crate) struct FileOutput {
    path: PathBuf,
    format: FileOutputFormat,
}

impl FileOutput {
    pub(crate) fn plan(path: &Path, format: Option<FileOutputFormat>) -> ClientResult<Self> {
        let format = detect_output_format(&path.to_string_lossy(), format)?;
        Ok(Self {
            path: path.to_owned(),
            format,
        })
    }

    pub(crate) fn format(&self) -> FileOutputFormat {
        self.format
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn needs_track_selection(&self) -> bool {
        matches!(
            self.format,
            FileOutputFormat::Mp4 | FileOutputFormat::Fmp4 | FileOutputFormat::Flv
        )
    }

    pub(crate) fn spawn(
        self,
        mode: FlvOutputMode,
        cancel: CancellationToken,
        track_selection: TrackSelection,
    ) -> MediaSinkHandle {
        match self.format {
            FileOutputFormat::Flv => spawn_selected_flv(self.path, mode, cancel, track_selection),
            FileOutputFormat::Mp4 | FileOutputFormat::Fmp4 => {
                spawn_movie_sink(self.path, self.format, cancel, track_selection)
            }
            FileOutputFormat::Ts => spawn_ts_file_sink(self.path, cancel),
        }
    }
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// Check every file identity before starting a producer. The named
/// destination stays untouched until all workers have completed.
pub(crate) fn prepare_outputs<'a>(
    input: Option<&Path>,
    outputs: impl IntoIterator<Item = &'a Path>,
    path: Option<&'a Path>,
) -> ClientResult<PreparedTap> {
    // Only media outputs interpret "-" as stdout.
    let path = path.map(|p| {
        if p == Path::new("-") {
            Path::new("./-")
        } else {
            p
        }
    });
    validate_targets(input, outputs.into_iter().chain(path))?;
    PreparedTap::stage(path)
}

/// Check the entire output set before starting a source, and again after a long recording.
/// Resolve directory aliases without creating any destination or changing what gets renamed.
fn validate_targets<'a>(
    input: Option<&Path>,
    paths: impl IntoIterator<Item = &'a Path>,
) -> ClientResult<()> {
    #[derive(PartialEq, Eq, Hash)]
    enum Target {
        Stdout,
        Existing(Handle),
        New(PathBuf),
    }

    let mut seen = HashSet::new();
    for (index, path) in paths.into_iter().enumerate() {
        let invalid =
            |why: &str| ClientError::InvalidArgument(format!("output #{}: {why}", index + 1));
        let key = if path == Path::new("-") {
            Target::Stdout
        } else {
            let name = path
                .file_name()
                .ok_or_else(|| invalid("expected a file name"))?;
            let dir = parent(path)
                .canonicalize()
                .ctx(ClientError::OutputDirectory, |_| {
                    frame!("recording.resolve_directory", output = index + 1)
                })?;
            if !dir.is_dir() {
                return Err(invalid("parent is not a directory"));
            }
            match path.symlink_metadata() {
                Ok(meta) if !meta.is_file() => return Err(invalid("expected a regular file")),
                Ok(_) => Target::Existing(Handle::from_path(path)?),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Target::New(dir.join(name)),
                Err(e) => return Err(e.into()),
            }
        };
        if !seen.insert(key) {
            return Err(invalid("duplicate output destination"));
        }
    }
    // Inputs may be symlinks. Follow them for identity checks, but never
    // follow a symlink at an output name when installing a replacement.
    if let Some(src) = input.filter(|p| *p != Path::new("-"))
        && !seen.is_empty()
        && src.metadata()?.is_file()
        && seen.contains(&Target::Existing(Handle::from_path(src)?))
    {
        return Err(ClientError::InvalidArgument(
            "a file destination refers to the input file".into(),
        ));
    }
    Ok(())
}

pub(crate) struct PreparedRecording {
    target: PathBuf,
    temporary: TempPath,
}

// Write to File directly. NamedTempFile wraps write errors with a path
// and hides the OS error code. TempPath still owns removal on every exit.
pub(crate) struct StagedRecording {
    pub(crate) writer: BufWriter<fs::File>,
    target: PathBuf,
    temporary: TempPath,
}

impl StagedRecording {
    pub(crate) fn open(target: PathBuf) -> io::Result<Self> {
        let (file, temporary) =
            NamedTempFile::with_prefix_in(".yams-tmp-", parent(&target))?.into_parts();
        Ok(Self {
            writer: BufWriter::new(file),
            target,
            temporary,
        })
    }

    #[cfg(test)]
    pub(crate) fn make_read_only(&mut self, capacity: usize) {
        self.writer = BufWriter::with_capacity(capacity, fs::File::open(&self.temporary).unwrap());
    }

    pub(crate) fn discard(self) {
        // Do not retry a failed write on BufWriter::drop.
        drop(self.writer.into_parts());
    }

    pub(crate) fn finish(self) -> ClientResult<PreparedRecording> {
        let file = self
            .writer
            .into_inner()
            .map_err(|error| {
                let (cause, writer) = error.into_parts();
                drop(writer.into_parts());
                cause
            })
            .ctx(ClientError::RecordingFlush, |e| {
                frame!("recording.flush").with_reason(e.diagnostic())
            })?;
        file.sync_all().ctx(ClientError::RecordingSync, |e| {
            frame!("recording.sync").with_reason(e.diagnostic())
        })?;
        Ok(PreparedRecording {
            target: self.target,
            temporary: self.temporary,
        })
    }
}

/// Rollback is needed only for batches. A hard link preserves a previous recording
/// without copying its media or taking the old name offline during preparation.
struct Replacement {
    target: PathBuf,
    staging: TempDir,
    had_original: bool,
}

impl Replacement {
    fn prepare(file: &PreparedRecording) -> io::Result<Self> {
        let staging = tempfile::Builder::new()
            .prefix(".yams-tmp-")
            .tempdir_in(parent(&file.target))?;
        fs::hard_link(&file.temporary, staging.path().join("staged"))?;
        let had_original = file.target.try_exists()?;
        if had_original {
            fs::hard_link(&file.target, staging.path().join("original"))?;
        }
        Ok(Self {
            target: file.target.clone(),
            staging,
            had_original,
        })
    }

    fn restore(self) -> Result<(), RollbackFailure> {
        // Never undo a replacement made by a different writer. A failed
        // identity check must also preserve the original backup.
        let staged = self.staging.path().join("staged");
        let ours = same_file::is_same_file(&self.target, &staged).and_then(|same| {
            if same {
                Ok(())
            } else {
                Err(io::Error::other("output changed during rollback"))
            }
        });
        let _ = fs::remove_file(&staged);
        if self.had_original {
            ours.and_then(|()| fs::rename(self.staging.path().join("original"), &self.target))
                .map_err(|source| RollbackFailure::Retained {
                    backup: self.staging.keep().join("original"),
                    source,
                })
        } else {
            ours.and_then(|()| fs::remove_file(&self.target))
                .map_err(RollbackFailure::Remove)
        }
    }
}

/// Each rename is atomic. A later failure rolls back earlier names in reverse
/// order, but a batch across directories cannot be made crash-atomic.
pub(crate) fn publish_recordings(
    files: Vec<PreparedRecording>,
    cancel: &CancellationToken,
) -> ClientResult<()> {
    validate_targets(None, files.iter().map(|f| f.target.as_path()))?;
    let undo = if files.len() > 1 {
        files
            .iter()
            .map(Replacement::prepare)
            .collect::<io::Result<Vec<_>>>()?
    } else {
        Vec::new()
    };
    if cancel.is_cancelled() {
        return Err(client_utils::errors::ClientUtilsError::Cancelled.into());
    }
    install(files, undo)
}

fn install(files: Vec<PreparedRecording>, mut undo: Vec<Replacement>) -> ClientResult<()> {
    for (index, file) in files.into_iter().enumerate() {
        // Two different spellings may alias on this filesystem even if neither
        // destination existed during preflight. Only replace a known predecessor.
        let result = if undo.get(index).is_some_and(|r| !r.had_original) {
            file.temporary.persist_noclobber(&file.target)
        } else {
            file.temporary.persist(&file.target)
        };
        if let Err(err) = result {
            undo.truncate(index);
            let failures = undo
                .into_iter()
                .rev()
                .filter_map(|r| r.restore().err())
                .collect::<Vec<_>>();
            if failures.is_empty() {
                return Err(err.error.into());
            }
            return Err(ClientError::RecordingRollback {
                source: err.error,
                failures,
            });
        }
    }
    Ok(())
}

/// Containers can wait until the first muxed bytes before touching the filesystem.
pub(super) struct RecordingStage {
    target: PathBuf,
    file: Option<StagedRecording>,
}

impl RecordingStage {
    pub(super) fn writer(&mut self) -> ClientResult<&mut BufWriter<fs::File>> {
        let file = match &mut self.file {
            Some(file) => file,
            slot @ None => slot.insert(
                StagedRecording::open(self.target.clone())
                    .ctx(ClientError::RecordingOpen, |e| {
                        frame!("recording.stage").with_reason(e.diagnostic())
                    })?,
            ),
        };
        Ok(&mut file.writer)
    }
}

/// All containers use the same staging and cleanup path. The blocking worker returns as soon
/// as its file is ready, even while a sibling is still waiting for a network acknowledgement.
pub(super) fn spawn_recording(
    target: PathBuf,
    cancel: CancellationToken,
    write: impl FnOnce(
        &mut RecordingStage,
        RecordingFrames,
        CancellationToken,
    ) -> ClientResult<SinkReport>
    + Send
    + 'static,
) -> MediaSinkHandle {
    let (tx, rx) = recording_channel();
    let stop = cancel.child_token();
    let worker_stop = stop.clone();
    let task = tokio::task::spawn_blocking(move || {
        let started = Instant::now();
        let mut staged = RecordingStage { target, file: None };
        let mut report = match write(&mut staged, rx, worker_stop) {
            Ok(report) => report,
            Err(error) => {
                if let Some(file) = staged.file {
                    file.discard();
                }
                return Err(error);
            }
        };
        report.target = Some(staged.target.display().to_string());
        if report.bytes_sent == 0 {
            report.elapsed_ms = started.elapsed().as_millis() as u64;
            return Ok(SinkCompletion::Complete(report));
        }
        let file = staged
            .file
            .ok_or_else(|| io::Error::other("recording reported bytes before opening the output"))?
            .finish()?;
        report.elapsed_ms = started.elapsed().as_millis() as u64;
        Ok(SinkCompletion::Prepared(file, report))
    });
    MediaSinkHandle {
        tx,
        task,
        kind: SinkKind::Recording { stop },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rollback_preserves_the_cause_and_backup_when_a_different_writer_takes_over() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("capture.flv");
        fs::write(&target, b"original").unwrap();
        let file = PreparedRecording {
            target: target.clone(),
            temporary: NamedTempFile::new_in(dir.path()).unwrap().into_temp_path(),
        };
        let replacement = Replacement::prepare(&file).unwrap();
        file.temporary.persist(&target).unwrap();
        let other = NamedTempFile::new_in(dir.path()).unwrap().into_temp_path();
        fs::write(&other, b"other").unwrap();
        other.persist(&target).unwrap();

        let failure = replacement.restore().unwrap_err();
        let RollbackFailure::Retained { backup, source } = failure else {
            panic!()
        };
        assert_eq!(source.kind(), io::ErrorKind::Other);
        assert_eq!(fs::read(&target).unwrap(), b"other");
        assert_eq!(fs::read(backup).unwrap(), b"original");
    }

    #[test]
    fn late_rename_failure_restores_prior_files_and_removes_fresh_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old.mp4");
        let fresh = dir.path().join("fresh.flv");
        let last = dir.path().join("last.m4s");
        fs::write(&old, b"original").unwrap();
        let files = [&old, &fresh, &last]
            .into_iter()
            .map(|target| {
                let temporary = NamedTempFile::new_in(dir.path()).unwrap().into_temp_path();
                fs::write(&temporary, b"replacement").unwrap();
                PreparedRecording {
                    target: target.clone(),
                    temporary,
                }
            })
            .collect::<Vec<_>>();
        let undo = files
            .iter()
            .map(Replacement::prepare)
            .collect::<io::Result<_>>()
            .unwrap();

        // A filesystem change after preflight forces the third rename to fail.
        fs::write(&last, b"another writer").unwrap();
        assert!(install(files, undo).is_err());
        assert_eq!(fs::read(old).unwrap(), b"original");
        assert!(!fresh.exists());
        assert_eq!(fs::read(last).unwrap(), b"another writer");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }
}
