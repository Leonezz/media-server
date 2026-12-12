//! Platform-independent blocking work for analyzer frontends. Call the work
//! functions on a background executor and deliver their results on the UI thread.
pub mod decode;
pub mod thumbnails;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use analyzer_app::{LiveSnapshotBase, PreparedSession};
use analyzer_core::{
    AnalysisSession, AnalyzerResult, ExportRange, export_doctor_json, export_doctor_markdown,
    export_sample_bytes,
};
use analyzer_decode::build_decodable_demo_flv_bytes;
use analyzer_live::{CaptureOptions, LiveCaptureHandle};

pub type OpenedSession = (String, Option<PathBuf>, PreparedSession);

#[derive(Default)]
pub struct FileBatch {
    pub sessions: Vec<OpenedSession>,
    pub errors: Vec<String>,
}

pub fn open_files(paths: Vec<PathBuf>) -> FileBatch {
    let mut batch = FileBatch::default();
    for path in paths {
        match AnalysisSession::open_file(&path) {
            Ok(session) => batch.sessions.push((
                session.name.clone(),
                Some(path),
                PreparedSession::new(session),
            )),
            Err(error) => batch.errors.push(format!("{}: {error}", path.display())),
        }
    }
    batch
}

pub fn initial_sessions(paths: Vec<PathBuf>) -> FileBatch {
    let mut batch = open_files(paths);
    if batch.sessions.is_empty() {
        let demo = AnalysisSession::from_bytes("demo.flv", build_decodable_demo_flv_bytes(), None)
            .expect("built-in demo stream loads");
        batch.sessions.push((
            "demo.flv (built-in)".into(),
            None,
            PreparedSession::new(demo),
        ));
    }
    batch
}

/// The immutable snapshot is selected *before* opening the native save dialog.
/// A live update or tab switch cannot change the bytes being exported.
pub enum Export {
    Slice(ExportRange),
    Report,
}

impl Export {
    pub fn write(
        &self,
        session: &AnalysisSession,
        path: &Path,
        open_recordings: &[PathBuf],
    ) -> AnalyzerResult<()> {
        use analyzer_core::export::write_export;

        match self {
            Self::Slice(range) => write_export(
                path,
                &export_sample_bytes(session, *range)?,
                open_recordings,
            ),
            Self::Report => {
                let report = if path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
                {
                    export_doctor_json(session)?
                } else {
                    export_doctor_markdown(session)
                };
                write_export(path, report.as_bytes(), open_recordings)
            }
        }
    }
}

pub fn start_capture(url: String) -> Result<(Arc<LiveCaptureHandle>, PreparedSession), String> {
    start_capture_with_options(url, false)
}

pub fn start_capture_with_options(
    url: String,
    strip_transport: bool,
) -> Result<(Arc<LiveCaptureHandle>, PreparedSession), String> {
    let handle = LiveCaptureHandle::start_with_options(
        url,
        CaptureOptions {
            strip_transport,
            ..Default::default()
        },
    )
    .map_err(|err| err.to_string())?;
    let (_, snapshot) = handle
        .snapshot_if_changed(0)
        .ok_or_else(|| "Initial capture snapshot unavailable".to_owned())?;
    Ok((handle, PreparedSession::from_arc(snapshot)))
}

pub fn poll_capture(
    handle: &LiveCaptureHandle,
    base: LiveSnapshotBase,
    terminal: bool,
) -> Option<PreparedSession> {
    // Even an idle terminal transition must release the tab's live state.
    let since = if terminal { 0 } else { base.revision() };
    handle
        .snapshot_if_changed(since)
        .map(|(_, snapshot)| base.prepare(snapshot))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_transport_rejects_non_http_schemes_before_connecting() {
        for scheme in ["rtmp", "rtmps", "rtsp", "rtsps", "moq", "moqt"] {
            let message =
                start_capture_with_options(format!("{scheme}://127.0.0.1:1/secret"), true)
                    .err()
                    .expect("non-HTTP capture must reject Strip transport");
            assert!(message.contains("Strip transport"));
            assert!(!message.contains("secret"));
        }
    }

    #[test]
    fn export_cannot_truncate_an_open_recording_or_its_hard_link() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("test.flv");
        let alias = dir.path().join("other.flv");
        let bytes = build_decodable_demo_flv_bytes();
        std::fs::write(&input, &bytes).unwrap();
        std::fs::hard_link(&input, &alias).unwrap();
        let session = AnalysisSession::open_file(&input).unwrap();
        for dest in [&input, &alias] {
            assert!(
                Export::Report
                    .write(&session, dest, std::slice::from_ref(&input))
                    .is_err()
            );
            assert_eq!(std::fs::read(dest).unwrap(), bytes);
        }
        let output = dir.path().join("doctor.json");
        Export::Report.write(&session, &output, &[input]).unwrap();
        assert_eq!(
            std::fs::read_to_string(output).unwrap(),
            export_doctor_json(&session).unwrap()
        );
    }

    #[test]
    fn startup_does_not_mix_the_demo_with_real_recordings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.flv");
        std::fs::write(&path, build_decodable_demo_flv_bytes()).unwrap();
        let batch = initial_sessions(vec![dir.path().join("missing.flv"), path.clone()]);
        assert_eq!(batch.sessions.len(), 1);
        assert_eq!(batch.sessions[0].1.as_ref(), Some(&path));
        assert_eq!(batch.errors.len(), 1);
        assert!(
            open_files(vec![dir.path().join("missing.flv")])
                .sessions
                .is_empty()
        );
    }
}
