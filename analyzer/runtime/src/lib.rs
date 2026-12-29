//! Platform-independent blocking work for analyzer frontends. Call the work
//! functions on a background executor and deliver their results on the UI thread.
pub mod context;
pub mod decode;
pub mod dependencies;
mod display;
pub mod files;
pub mod reference_scan;
pub mod thumbnails;
pub mod video_preview;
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
use analyzer_playback::{
    AudioContext, ChannelLayout, DecodedAudioChunk, Speaker, frame::measured_ranges,
};
use yams_diagnostics::ResultExt;
pub type OpenedSession = (String, Option<PathBuf>, PreparedSession);

/// Identifies the selection without sending paths into diagnostic output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenTarget {
    /// Zero-based index into the original selection, as in FileProgress.
    File(usize),
    Pair,
    Example,
}

#[derive(Default)]
pub struct FileBatch {
    pub sessions: Vec<OpenedSession>,
    pub errors: Vec<(OpenTarget, AnalyzerError)>,
}

/// Only the explicit example action constructs synthetic transport and media.
pub fn open_example(example: AnalyzerResult<(&'static str, AnalysisSession)>) -> FileBatch {
    let mut batch = FileBatch::default();
    match example {
        Ok((title, demo)) => batch
            .sessions
            .push((title.into(), None, PreparedSession::new(demo))),
        Err(error) => batch.errors.push((OpenTarget::Example, error)),
    }
    batch
}

/// The immutable snapshot is selected *before* opening the native save dialog.
/// A live update or tab switch cannot change the bytes being exported.
pub enum Export {
    Slice(ExportRequest),
    Report,
    Dependencies(Arc<analyzer_playback::dependencies::DependencyGraph>),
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
        use analyzer_core::export::{ExistingFile, write_export};

        match self {
            Self::Slice(range) => analyzer_core::export::write_sample(
                session,
                *range,
                path,
                open_recordings,
                ExistingFile::Replace,
            )
            .map(|_| ()),
            Self::Audio { context, samples } => write_export(
                path,
                &wave_bytes(&context.pcm, samples.clone())?,
                open_recordings,
                ExistingFile::Replace,
            ),
            Self::Dependencies(graph) => {
                if !graph.belongs_to(session) {
                    return Err(analyzer_playback::dependencies::DependencyError::RevisionMismatch)
                        .diagnose(AnalyzerError::Dependency);
                }
                write_export(
                    path,
                    &graph.json().diagnose(AnalyzerError::Dependency)?,
                    open_recordings,
                    ExistingFile::Replace,
                )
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
                write_export(
                    path,
                    report.as_bytes(),
                    open_recordings,
                    ExistingFile::Replace,
                )
            }
        }
    }
}

/// A WAVE speaker mask implies ascending speaker order. Preserve unlocated
/// or differently ordered channels as discrete channels (zero mask).
fn wave_mask(layout: &ChannelLayout) -> u32 {
    let mut mask = 0;
    for speaker in layout.speakers() {
        let bit = match speaker {
            Speaker::FrontLeft => 1,
            Speaker::FrontRight => 2,
            Speaker::FrontCenter | Speaker::Mono => 4,
            Speaker::Lfe => 8,
            Speaker::BackLeft => 0x10,
            Speaker::BackRight => 0x20,
            Speaker::FrontLeftOfCenter => 0x40,
            Speaker::FrontRightOfCenter => 0x80,
            Speaker::BackCenter => 0x100,
            Speaker::SideLeft => 0x200,
            Speaker::SideRight => 0x400,
            Speaker::TopCenter => 0x800,
            Speaker::TopFrontLeft => 0x1000,
            Speaker::TopFrontCenter => 0x2000,
            Speaker::TopFrontRight => 0x4000,
            Speaker::TopBackLeft => 0x8000,
            Speaker::TopBackCenter => 0x10000,
            Speaker::TopBackRight => 0x20000,
            Speaker::Lfe2
            | Speaker::WideLeft
            | Speaker::WideRight
            | Speaker::SurroundLeft
            | Speaker::SurroundRight
            | Speaker::TopSurroundLeft
            | Speaker::TopSurroundRight
            | Speaker::SurroundDirectLeft
            | Speaker::SurroundDirectRight
            | Speaker::TopSideLeft
            | Speaker::TopSideRight
            | Speaker::BottomFrontCenter
            | Speaker::BottomFrontLeft
            | Speaker::BottomFrontRight
            | Speaker::DualMonoLeft
            | Speaker::DualMonoRight
            | Speaker::Discrete(_) => return 0,
        };
        if bit <= mask {
            return 0;
        }
        mask |= bit;
    }
    mask
}

/// Preserve the decoded f32 samples, including peaks above full scale. The
/// half-open selection always counts samples per channel, never scalar values.
/// Playback exports use silence for gaps. An exact interval request rejects
/// incomplete measurements before reaching this encoder.
pub fn wave_bytes(pcm: &DecodedAudioChunk, samples: Range<usize>) -> AnalyzerResult<Vec<u8>> {
    let invalid = || analyzer_core::AnalyzerError::InvalidRange("Invalid PCM selection".into());
    let channels = pcm.layout.len();
    if !(1..=context::MAX_CHANNELS).contains(&channels)
        || !pcm.samples.len().is_multiple_of(channels)
        || pcm.sample_rate == 0
        || samples.is_empty()
        || samples.len() > context::MAX_PCM_VALUES / channels
        || samples.end > pcm.samples.len() / channels
        || !pcm.valid_gaps()
        || measured_ranges(&pcm.gaps, samples.clone()).next().is_none()
    {
        return Err(invalid());
    }
    let extended = !matches!(
        pcm.layout.speakers(),
        [Speaker::Mono] | [Speaker::FrontLeft, Speaker::FrontRight]
    );
    let block = channels as u16 * 4;
    let count = u32::try_from(samples.len()).map_err(|_| invalid())?;
    let rate = pcm
        .sample_rate
        .checked_mul(block.into())
        .ok_or_else(invalid)?;
    let bytes = count.checked_mul(block.into()).ok_or_else(invalid)?;
    let riff = bytes
        .checked_add(if extended { 72 } else { 50 })
        .ok_or_else(invalid)?;
    let mut out = Vec::with_capacity((riff as usize).checked_add(8).ok_or_else(invalid)?);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff.to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&(if extended { 40_u32 } else { 18 }).to_le_bytes());
    out.extend_from_slice(&(if extended { 0xfffe_u16 } else { 3 }).to_le_bytes());
    out.extend_from_slice(&(channels as u16).to_le_bytes());
    out.extend_from_slice(&pcm.sample_rate.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&block.to_le_bytes());
    out.extend_from_slice(&32_u16.to_le_bytes());
    if extended {
        out.extend_from_slice(&22_u16.to_le_bytes());
        out.extend_from_slice(&32_u16.to_le_bytes());
        out.extend_from_slice(&wave_mask(&pcm.layout).to_le_bytes());
        // KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, encoded as a little-endian GUID.
        out.extend_from_slice(&[3, 0, 0, 0, 0, 0, 16, 0, 128, 0, 0, 170, 0, 56, 155, 113]);
    } else {
        out.extend_from_slice(&0_u16.to_le_bytes());
    }
    out.extend_from_slice(b"fact");
    out.extend_from_slice(&4_u32.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&bytes.to_le_bytes());
    let data_start = out.len();
    for run in measured_ranges(&pcm.gaps, samples.clone()) {
        out.resize(
            data_start + (run.start - samples.start) * usize::from(block),
            0,
        );
        for value in &pcm.samples[run.start * channels..run.end * channels] {
            out.extend_from_slice(&value.to_le_bytes());
        }
    }
    out.resize(data_start + bytes as usize, 0);
    Ok(out)
}

pub fn poll_capture(
    snapshot_if_changed: impl FnOnce(u64) -> AnalyzerResult<Option<(u64, Arc<AnalysisSession>)>>,
    base: LiveSnapshotBase,
    terminal: bool,
) -> AnalyzerResult<Option<PreparedSession>> {
    // Even an idle terminal transition must release the tab's live state.
    let since = if terminal { 0 } else { base.revision() };
    Ok(snapshot_if_changed(since)?.map(|(_, snapshot)| base.prepare(snapshot)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_decode::build_decodable_demo_flv_bytes;
    use analyzer_live::{LiveCaptureError, capture::start_capture_with_options};

    #[test]
    fn float_wave_selection_preserves_channel_order_and_unclipped_peaks() {
        let pcm = DecodedAudioChunk {
            gaps: Vec::new(),
            layout: analyzer_playback::ChannelLayout::stereo(),
            probe: None,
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
    fn wav_preserves_gap_duration_only_when_the_selection_contains_audio() {
        let pcm = DecodedAudioChunk {
            sample_rate: 48_000,
            layout: ChannelLayout::mono(),
            probe: None,
            gaps: vec![0..2, 3..5, 6..7],
            samples: vec![9., 9., 0.5, 9., 9., -0.25, 9.],
        };
        assert!(wave_bytes(&pcm, 3..5).is_err());
        let wave = wave_bytes(&pcm, 1..7).unwrap();
        let values = wave[58..]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&v| f32::from_le_bytes(v))
            .collect::<Vec<_>>();
        assert_eq!(values, [0., 0.5, 0., 0., -0.25, 0.]);
    }

    #[test]
    fn wave_speaker_mask_distinguishes_back_and_side_channels() {
        use Speaker::*;
        let rear =
            ChannelLayout::new([FrontLeft, FrontRight, FrontCenter, Lfe, BackLeft, BackRight]);
        assert_eq!(wave_mask(&rear), 0x3f);
        let wide = ChannelLayout::new([
            FrontLeft,
            FrontRight,
            FrontCenter,
            Lfe,
            BackLeft,
            BackRight,
            FrontLeftOfCenter,
            FrontRightOfCenter,
        ]);
        assert_eq!(wave_mask(&wide), 0xff);
        let height = ChannelLayout::new([
            FrontLeft,
            FrontRight,
            FrontCenter,
            Lfe,
            BackLeft,
            BackRight,
            TopFrontLeft,
            TopFrontRight,
        ]);
        assert_eq!(wave_mask(&height), 0x503f);
        assert_eq!(
            wave_mask(&ChannelLayout::new([TopCenter, TopSideLeft, Lfe2])),
            0
        );
        assert_eq!((wide.label(6), wide.label(7)), ("FLC".into(), "FRC".into()));
        assert_eq!((rear.label(4), rear.label(5)), ("BL".into(), "BR".into()));
        assert_eq!(wave_mask(&ChannelLayout::surround_5_1()), 0x60f);
        assert_eq!(
            wave_mask(&ChannelLayout::new([SurroundLeft, SurroundRight])),
            0
        );
        assert_eq!(
            wave_mask(&ChannelLayout::new([TopSurroundLeft, TopSurroundRight])),
            0
        );
        assert_eq!(wave_mask(&ChannelLayout::new([BackRight, BackLeft])), 0);
    }

    #[test]
    fn float_wave_retains_native_speakers_and_discrete_channels() {
        let mut pcm = DecodedAudioChunk {
            gaps: Vec::new(),
            layout: ChannelLayout::surround_5_1(),
            sample_rate: 48_000,
            samples: (0..18).map(|i| i as f32 - 9.).collect(),
            probe: None,
        };
        let wave = wave_bytes(&pcm, 1..3).unwrap();
        let u32_at = |i| u32::from_le_bytes(wave[i..i + 4].try_into().unwrap());
        assert_eq!(u32_at(4) as usize, wave.len() - 8);
        assert_eq!(u32_at(16), 40);
        assert_eq!(&wave[20..24], &[0xfe, 0xff, 6, 0]);
        assert_eq!(u32_at(28), 48_000 * 24);
        assert_eq!(u32_at(40), 0x60f);
        assert_eq!(u32_at(44), 3);
        assert_eq!(u32_at(68), 2);
        assert_eq!(&wave[72..76], b"data");
        assert_eq!(u32_at(76), 48);
        assert_eq!(
            &wave[80..],
            pcm.samples[6..]
                .iter()
                .flat_map(|x| x.to_le_bytes())
                .collect::<Vec<_>>()
        );
        for layout in [
            ChannelLayout::discrete(6),
            ChannelLayout::new([
                Speaker::FrontLeft,
                Speaker::FrontRight,
                Speaker::WideLeft,
                Speaker::WideRight,
                Speaker::SurroundDirectLeft,
                Speaker::SurroundDirectRight,
            ]),
            ChannelLayout::new([Speaker::DualMonoLeft, Speaker::DualMonoRight]),
            ChannelLayout::new([Speaker::FrontRight, Speaker::FrontLeft]),
        ] {
            pcm.layout = layout;
            let discrete = wave_bytes(&pcm, 1..3).unwrap();
            assert_eq!(&discrete[40..44], &[0; 4]);
            let stride = pcm.layout.len();
            assert_eq!(
                &discrete[80..],
                pcm.samples[stride..3 * stride]
                    .iter()
                    .flat_map(|x| x.to_le_bytes())
                    .collect::<Vec<_>>()
            );
        }
        pcm.samples.pop();
        assert!(wave_bytes(&pcm, 0..1).is_err());

        pcm.layout = ChannelLayout::discrete(255);
        pcm.samples = (0..510).map(|i| i as f32).collect();
        let wide = wave_bytes(&pcm, 1..2).unwrap();
        assert_eq!(&wide[22..24], &255_u16.to_le_bytes());
        assert_eq!(&wide[32..34], &1020_u16.to_le_bytes());
        assert_eq!(&wide[40..44], &[0; 4]);
        assert_eq!(&wide[80..84], &255_f32.to_le_bytes());
        assert_eq!(&wide[1096..], &509_f32.to_le_bytes());
        pcm.layout = ChannelLayout::discrete(256);
        pcm.samples.resize(512, 0.);
        assert!(wave_bytes(&pcm, 0..1).is_err());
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
            Some(analyzer_inputs::protocols::MOQ),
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
        let session = analyzer_inputs::Inputs::open_file(&input).unwrap();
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
        let open = |paths| files::FileRequest::default().run(&analyzer_live::Recordings, paths);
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
        let example = open_example(analyzer_decode::demo::example());
        assert_eq!(example.sessions.len(), 1);
        assert!(example.errors.is_empty());
        assert!(example.sessions[0].1.is_none());
    }
}
