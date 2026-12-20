//! Platform-independent blocking work for analyzer frontends. Call the work
//! functions on a background executor and deliver their results on the UI thread.
pub mod decode;
pub mod dependencies;
pub mod files;
pub mod reference_scan;
pub mod thumbnails;
pub mod waveforms;

use std::{
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};

use analyzer_app::{LiveSnapshotBase, PreparedSession};
use analyzer_core::{
    AnalysisSession, AnalyzerError, AnalyzerResult, ExportRequest, export_doctor_json,
    export_doctor_markdown,
};
use analyzer_decode::{AudioContext, DecodedAudioChunk, build_decodable_demo_flv_bytes};
use analyzer_live::{
    CaptureOptions, LiveCaptureError, LiveCaptureHandle, LiveCaptureResult, LiveProtocol,
};

pub type OpenedSession = (String, Option<PathBuf>, PreparedSession);

/// Identifies the selection without sending paths into diagnostic output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenTarget {
    /// Zero-based index into the original selection, as in FileProgress.
    File(usize),
    Mp4Pair,
    Example,
}

#[derive(Default)]
pub struct FileBatch {
    pub sessions: Vec<OpenedSession>,
    pub errors: Vec<(OpenTarget, AnalyzerError)>,
}

/// Only the explicit example action constructs synthetic transport and media.
pub fn open_example() -> FileBatch {
    let mut batch = FileBatch::default();
    match analyzer_core::demo::http_flv_demo(build_decodable_demo_flv_bytes()) {
        Ok(demo) => batch.sessions.push((
            "demo.flv (built-in HTTP)".into(),
            None,
            PreparedSession::new(demo),
        )),
        Err(error) => batch.errors.push((OpenTarget::Example, error)),
    }
    batch
}

/// The immutable snapshot is selected *before* opening the native save dialog.
/// A live update or tab switch cannot change the bytes being exported.
pub enum Export {
    Slice(ExportRequest),
    Report,
    Dependencies(Arc<analyzer_core::dependencies::DependencyGraph>),
    Audio {
        context: Arc<AudioContext>,
        samples: Range<usize>,
    },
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
            Self::Slice(range) => {
                analyzer_core::export::write_sample(session, *range, path, open_recordings)
                    .map(|_| ())
            }
            Self::Audio { context, samples } => write_export(
                path,
                &wave_bytes(&context.pcm, samples.clone())?,
                open_recordings,
            ),
            Self::Dependencies(graph) => {
                if !graph.belongs_to(session) {
                    return Err(
                        analyzer_core::dependencies::DependencyError::RevisionMismatch.into(),
                    );
                }
                write_export(path, &graph.json()?, open_recordings)
            }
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

/// Preserve the decoded f32 samples, including peaks above full scale. The
/// half-open selection always counts samples per channel, never scalar values.
fn wave_bytes(pcm: &DecodedAudioChunk, samples: Range<usize>) -> AnalyzerResult<Vec<u8>> {
    let invalid = || analyzer_core::AnalyzerError::InvalidRange("Invalid PCM selection".into());
    let channels = usize::from(pcm.channels);
    if !(1..=2).contains(&channels)
        || pcm.sample_rate == 0
        || samples.is_empty()
        || samples.end > pcm.samples.len() / channels
    {
        return Err(invalid());
    }
    let block = pcm.channels * 4;
    let count = u32::try_from(samples.len()).map_err(|_| invalid())?;
    let rate = pcm
        .sample_rate
        .checked_mul(block.into())
        .ok_or_else(invalid)?;
    let bytes = count.checked_mul(block.into()).ok_or_else(invalid)?;
    let riff = bytes.checked_add(50).ok_or_else(invalid)?;
    let mut out = Vec::with_capacity(8 + riff as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff.to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&18_u32.to_le_bytes());
    out.extend_from_slice(&3_u16.to_le_bytes()); // WAVE_FORMAT_IEEE_FLOAT
    out.extend_from_slice(&pcm.channels.to_le_bytes());
    out.extend_from_slice(&pcm.sample_rate.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&block.to_le_bytes());
    out.extend_from_slice(&32_u16.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());
    out.extend_from_slice(b"fact");
    out.extend_from_slice(&4_u32.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&bytes.to_le_bytes());
    for value in &pcm.samples[samples.start * channels..samples.end * channels] {
        out.extend_from_slice(&value.to_le_bytes());
    }
    Ok(out)
}

pub fn start_capture(
    url: String,
    protocol: Option<LiveProtocol>,
) -> LiveCaptureResult<(Arc<LiveCaptureHandle>, PreparedSession)> {
    start_capture_with_options(url, protocol, false)
}

pub fn start_capture_with_options(
    url: String,
    protocol: Option<LiveProtocol>,
    strip_transport: bool,
) -> LiveCaptureResult<(Arc<LiveCaptureHandle>, PreparedSession)> {
    let handle = LiveCaptureHandle::start_with_options(
        url,
        CaptureOptions {
            protocol,
            strip_transport,
            ..Default::default()
        },
    )?;
    let (_, snapshot) = handle
        .snapshot_if_changed(0)
        .ok_or(LiveCaptureError::InitialSnapshot)?;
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
    fn float_wave_selection_preserves_channel_order_and_unclipped_peaks() {
        let pcm = DecodedAudioChunk {
            channels: 2,
            sample_rate: 48_000,
            samples: vec![0., 0., 1.125, -0.5, 0.25, -0.75, 1., 1.],
        };
        let wav = wave_bytes(&pcm, 1..3).unwrap();
        let u32_at = |offset| u32::from_le_bytes(wav[offset..offset + 4].try_into().unwrap());
        assert_eq!(u32_at(4) as usize, wav.len() - 8);
        assert_eq!(&wav[8..16], b"WAVEfmt ");
        assert_eq!(&wav[20..24], &[3, 0, 2, 0]);
        assert_eq!(u32_at(24), 48_000);
        assert_eq!(u32_at(28), 384_000);
        assert_eq!(&wav[38..42], b"fact");
        assert_eq!(u32_at(46), 2);
        assert_eq!(&wav[50..54], b"data");
        assert_eq!(u32_at(54), 16);
        assert_eq!(
            &wav[58..],
            pcm.samples[2..6]
                .iter()
                .flat_map(|s| s.to_le_bytes())
                .collect::<Vec<_>>()
        );
        for bad in [1..1, 1..5, usize::MAX - 1..usize::MAX] {
            assert!(wave_bytes(&pcm, bad).is_err());
        }
    }

    #[test]
    fn strip_transport_rejects_non_http_schemes_before_connecting() {
        for scheme in ["rtmp", "rtmps", "rtsp", "rtsps", "moq", "moqt"] {
            let error =
                start_capture_with_options(format!("{scheme}://127.0.0.1:1/secret"), None, true)
                    .err()
                    .expect("non-HTTP capture must reject Strip transport");
            assert!(matches!(error, LiveCaptureError::StripTransportUnsupported));
            let message = error.public_message();
            assert!(
                message.contains("Strip transport")
                    && message.contains("capture.strip_unsupported")
            );
            assert!(!message.contains("secret"));
        }

        let error = start_capture_with_options("https://127.0.0.1:1/secret".into(), None, false)
            .err()
            .expect("HTTPS capture without protocol must fail upfront");
        assert!(matches!(error, LiveCaptureError::ProtocolRequired));
        let message = error.public_message();
        assert!(message.contains("capture.protocol_required"));
        assert!(!message.contains("secret"));

        let error = start_capture_with_options(
            "https://127.0.0.1:1/secret".into(),
            Some(LiveProtocol::Moq),
            true,
        )
        .err()
        .expect("HTTPS MoQ capture must reject Strip transport");
        assert!(matches!(error, LiveCaptureError::StripTransportUnsupported));
        assert!(!error.public_message().contains("secret"));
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
        // A second source is protected as soon as opening starts, even before
        // it has a tab. Recheck aliases on every attempt.
        let (mut engine, _) =
            analyzer_app::WorkspaceEngine::new(vec![("example".into(), None, session.clone())]);
        engine.reduce(analyzer_app::AppCommand::OpenPaths(vec![input.clone()]));
        let protected = engine.protected_recordings();
        assert_eq!(protected, std::slice::from_ref(&input));
        for dest in [&input, &alias] {
            assert!(matches!(
                Export::Report.write(&session, dest, &protected),
                Err(AnalyzerError::ProtectedRecording)
            ));
            assert_eq!(std::fs::read(dest).unwrap(), bytes);
        }
        let private = dir.path().join("PRIVATE").join("doctor.json");
        let error = Export::Report
            .write(&session, &private, &protected)
            .unwrap_err();
        assert!(matches!(error, AnalyzerError::ExportIo(_)));
        let report = error.public_message();
        assert!(
            report.contains("export.create") && report.contains("io.not_found"),
            "{report}"
        );
        assert!(!report.contains("PRIVATE"));
        assert!(!private.exists());
        let output = dir.path().join("doctor.json");
        Export::Report.write(&session, &output, &[input]).unwrap();
        assert_eq!(
            std::fs::read_to_string(output).unwrap(),
            export_doctor_json(&session).unwrap()
        );
    }

    #[test]
    fn file_requests_never_substitute_the_example_for_missing_files() {
        let open = |paths| files::FileRequest::default().run(paths);
        assert!(open(Vec::new()).sessions.is_empty());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.flv");
        std::fs::write(&path, build_decodable_demo_flv_bytes()).unwrap();
        let failed = open(vec![dir.path().join("missing.flv")]);
        assert!(failed.sessions.is_empty());
        assert_eq!(failed.errors.len(), 1);
        assert_eq!(failed.errors[0].0, OpenTarget::File(0));
        let error = &failed.errors[0].1;
        assert!(matches!(error, AnalyzerError::RecordingIo(_)));
        assert_eq!(
            yams_diagnostics::find_source::<std::io::Error>(error)
                .unwrap()
                .kind(),
            std::io::ErrorKind::NotFound
        );
        assert!(error.public_message().contains("recording.open"));
        assert!(!error.public_message().contains("missing.flv"));
        let batch = open(vec![dir.path().join("missing.flv"), path.clone()]);
        assert_eq!(batch.sessions.len(), 1);
        assert_eq!(batch.sessions[0].1.as_ref(), Some(&path));
        assert_eq!(batch.errors.len(), 1);
        assert_eq!(batch.errors[0].0, OpenTarget::File(0));
        let other = open(vec![path, dir.path().join("missing.flv")]);
        assert_eq!(other.sessions.len(), 1);
        assert_eq!(other.errors.len(), 1);
        assert_eq!(other.errors[0].0, OpenTarget::File(1));
        let example = open_example();
        assert_eq!(example.sessions.len(), 1);
        assert!(example.errors.is_empty());
        assert!(example.sessions[0].1.is_none());
    }
}
