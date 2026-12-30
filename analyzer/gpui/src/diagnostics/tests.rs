use std::fs;

use analyzer_app::{AppCommand, DecodeGen, SessionId};
use analyzer_core::FrameKind;
use analyzer_decode::{ChannelView, build_decodable_demo_flv_bytes};
use analyzer_runtime::decode::{DecodeJob, DecodeKey, DecodeMode, DecodeQueue};
use gpui::profiler::{
    DrawPhases, FrameTiming, PresentTiming,
    journal::{ForegroundEvent, ForegroundJournalEntry as Entry, IntervalBoundary, PresentedFrame},
};
use tracing_subscriber::layer::SubscriberExt;

use super::*;

fn listen(recorder: &Recorder, capacity: usize) -> (Arc<Sink>, Receiver<Mark>) {
    let (tx, rx) = mpsc::sync_channel(capacity);
    let sink = Arc::new(Sink {
        tx,
        lost: Default::default(),
    });
    recorder.layer.0.store(Some(sink.clone()));
    (sink, rx)
}

#[test]
fn capture_filters_logs_and_strings_without_suppressing_its_own_trace_spans() {
    let recorder = Recorder::default();
    let (_, rx) = listen(&recorder, 8);
    let logging = tracing_subscriber::fmt::layer()
        .with_writer(io::sink)
        .with_filter(tracing_subscriber::filter::LevelFilter::ERROR);
    let subscriber = tracing_subscriber::registry()
        .with(logging)
        .with(recorder.layer());
    tracing::subscriber::with_default(subscriber, || {
        let _unrelated = tracing::info_span!("other", url = "private").entered();
        let _command = command(
            &AppCommand::StartLiveCapture {
                url: "https://secret.example/token".into(),
                protocol: Some(analyzer_inputs::protocols::HTTP_FLV),
                strip_transport: true,
            },
            SessionId(4),
        );
        let span = tracing::trace_span!(target: "analyzer::perf", "Rows",
            url = "secret", media = ?[1, 2, 3], rows = tracing::field::Empty, hit = false)
        .entered();
        span.record("rows", 12_usize);
        span.record("hit", true);
    });
    let marks: Vec<_> = rx.try_iter().collect();
    assert_eq!(marks.len(), 2);
    assert_eq!(marks[0].name, "Rows");
    assert_eq!(marks[0].fields.0.as_slice(), &[("hit", 1), ("rows", 12)]);
    assert_eq!(marks[1].fields.0.as_slice(), &[("session", 4)]);
}

#[test]
fn idle_profiler_skips_field_evaluation_and_can_restart_at_the_same_callsite() {
    let recorder = Recorder::default();
    let logging = tracing_subscriber::fmt::layer()
        .with_writer(io::sink)
        .with_filter(tracing_subscriber::EnvFilter::new("info"));
    let subscriber = tracing_subscriber::registry()
        .with(logging)
        .with(recorder.layer());
    tracing::subscriber::with_default(subscriber, || {
        assert!(!tracing::info_span!("ordinary log context").is_disabled());
        let mut visits = 0_u64;
        let mut record = || {
            let _span = tracing::trace_span!(target: "analyzer::perf", "Work if active",
                number = { visits += 1; visits })
            .entered();
        };
        for expected in 1..=2 {
            record();
            let (_, rx) = listen(&recorder, 1);
            record();
            recorder.layer.0.store(None);
            assert_eq!(
                rx.try_recv().unwrap().fields.0.as_slice(),
                &[("number", expected)]
            );
        }
        assert_eq!(visits, 2);
    });
}

#[test]
fn late_waits_cannot_extend_the_command_or_enter_a_subsequent_capture() {
    let recorder = Recorder::default();
    let (_, old) = listen(&recorder, 2);
    let subscriber = tracing_subscriber::registry().with(recorder.layer());
    tracing::subscriber::with_default(subscriber, || {
        let pending = {
            let _scope = command(&AppCommand::OpenExample, SessionId(7));
            tracing::trace_span!(target: "analyzer::wait", "Queue")
        };
        assert_eq!(old.try_recv().unwrap().name, "Open source");
        let (sink, next) = listen(&recorder, 1);
        drop(pending);
        assert_eq!(old.try_recv().unwrap().track, Track::Wait);
        for _ in 0..3 {
            let _scope = tracing::trace_span!(target: "analyzer::perf", "Work").entered();
        }
        assert_eq!(sink.lost.load(Ordering::Relaxed), 2);
        assert_eq!(next.try_recv().unwrap().name, "Work");
        assert!(next.try_recv().is_err());
    });
}

#[test]
fn real_decode_queue_distinguishes_coalescing_and_stale_delivery() {
    let recorder = Recorder::default();
    let (_, rx) = listen(&recorder, 40);
    let session = Arc::new(
        analyzer_inputs::Inputs::from_bytes("test.flv", build_decodable_demo_flv_bytes(), None)
            .unwrap(),
    );
    let key = DecodeKey {
        selection: Default::default(),
        session_id: SessionId(42),
        frame_id: session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap()
            .id,
        decode_gen: DecodeGen(1),
        mode: DecodeMode::Video(ChannelView::Rgb),
    };
    // Exercise the real cross-thread handoff. Keep both dispatchers registered
    // so a parallel, unsubscribed test cannot cache "never" for the shared
    // DecodeJob callsites using tracing's single-dispatcher fast path.
    let worker = tracing::Dispatch::new(tracing_subscriber::registry().with(recorder.layer()));
    let run = |job: DecodeJob| {
        let worker = worker.clone();
        thread::spawn(move || tracing::dispatcher::with_default(&worker, || job.run()))
            .join()
            .unwrap()
    };
    tracing::subscriber::with_default(
        tracing_subscriber::registry().with(recorder.layer()),
        || {
            let mut queue = DecodeQueue::new(analyzer_decode::playback());
            queue.enqueue(key, session.clone(), None);
            let done = run(queue.next_job(key.session_id).unwrap());
            for generation in [2, 3] {
                queue.enqueue(
                    DecodeKey {
                        decode_gen: DecodeGen(generation),
                        ..key
                    },
                    session.clone(),
                    None,
                );
            }
            assert!(queue.finish(done).is_none());
            let done = run(queue.next_job(key.session_id).unwrap());
            assert!(queue.finish(done).is_some());
        },
    );
    let marks: Vec<_> = rx.try_iter().collect();
    let has = |name, generation, field| {
        marks.iter().any(|m| {
            m.name == name
                && m.fields.0.contains(&("generation", generation))
                && m.fields.0.contains(&field)
        })
    };
    assert!(has("Wait for decoder", 2, ("coalesced", 1)));
    assert!(has("Wait for foreground", 1, ("discarded", 1)));
    assert!(has("Wait for foreground", 3, ("discarded", 0)));
    assert!(has("Decode worker", 3, ("session", 42)));
    assert!(marks.iter().any(|m| m.name == "YUV histogram"));
    assert!(marks.iter().any(|m| m.name == "Decode worker"
        && matches!(m.track, Track::Thread(id) if id != thread::current().id())));
}

#[test]
fn firefox_preserves_original_intervals_units_and_tracks_with_no_fake_samples() {
    let mut capture = Capture::new();
    let at = |ms| capture.origin + Duration::from_millis(ms);
    let frame = FrameTiming {
        window_id: 1_u64.into(),
        dirty_at: Some(at(1)),
        invalidations: 3,
        draw_start: at(2),
        draw_end: at(6),
        signal_at: Some(at(0)),
        refresh_interval: Some(Duration::from_millis(10)),
        phases: DrawPhases {
            request_layout: Duration::from_micros(250),
            prepaint: Duration::from_millis(2),
            paint: Duration::from_millis(1),
        },
    };
    let presentation = PresentTiming {
        window_id: frame.window_id,
        present_start: at(7),
        present_end: at(23),
        animation_interval: None,
    };
    let presented = PresentedFrame {
        frame,
        presentation,
    };
    let submit = Mark::from_gpui(Entry::Boundary(IntervalBoundary::Presented(presented))).unwrap();
    let draw = Mark::from_gpui(Entry::Event(ForegroundEvent::Draw(frame))).unwrap();
    capture.marks = vec![submit, draw, Mark::new(Track::Wait, "Queue", at(3))];
    let end = at(25);
    let profile = capture.encode(end);
    let dir = tempfile::tempdir().unwrap();
    let first = profile::save(&profile, dir.path()).unwrap();
    let second = profile::save(&profile, dir.path()).unwrap();
    assert_ne!(first, second);
    assert!(profile::save(&profile, &first).is_err());
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    let json: serde_json::Value = serde_json::from_reader(fs::File::open(first).unwrap()).unwrap();
    let threads = json["threads"].as_array().unwrap();
    assert_eq!(threads.len(), 2);
    let ui = threads.iter().find(|t| t["isMainThread"] == true).unwrap();
    assert_eq!(ui["samples"]["length"], 0);
    let table = &ui["markers"];
    assert_eq!(table["startTime"], serde_json::json!([2.0, 7.0]));
    assert_eq!(table["endTime"], serde_json::json!([6.0, 23.0]));
    assert_eq!(table["data"][0]["request_layout"], 0.25);
    assert_eq!(table["data"][0]["invalidations"], 3.0);
    assert_eq!(table["data"][1]["dirty_to_submit"], 22.0);
    assert_eq!(table["data"][1]["missed_refreshes"], 0.0);
    assert!(
        threads
            .iter()
            .any(|t| t["name"] == "Decode waits" && t["showMarkersInTimeline"] == true)
    );
}

#[test]
fn invalid_profile_duration_keeps_the_parse_error_without_the_input() {
    use yams_diagnostics::find_source;
    for seconds in [1, 120] {
        assert_eq!(profile_seconds(&seconds.to_string()).unwrap(), seconds);
    }
    for raw in ["0", "121"] {
        assert!(matches!(
            profile_seconds(raw),
            Err(ProfileError::DurationRange)
        ));
    }
    let error = profile_seconds("PRIVATE_SECONDS").unwrap_err();
    assert!(matches!(error, ProfileError::InvalidSeconds(_)));
    assert!(find_source::<std::num::ParseIntError>(&error).is_some());
    assert!(!format!("{error} {error:?}").contains("PRIVATE_SECONDS"));
}

#[test]
fn failed_profile_output_preserves_the_stage_and_logs_once_when_joined() {
    use yams_diagnostics::{DiagnosticReport, find_source, testing::LogBuffer};
    struct FailOutput {
        on_flush: bool,
    }
    impl io::Write for FailOutput {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.on_flush {
                Ok(buf.len())
            } else {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "PRIVATE_WRITER"))
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::new(io::ErrorKind::StorageFull, "PRIVATE_FLUSH"))
        }
    }
    let logs = LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(logs.writer())
        .without_time()
        .with_ansi(false)
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("PRIVATE_PATH");
    fs::write(&path, b"existing").unwrap();
    let profile = Capture::new().encode(Instant::now());
    let directory = profile::save(&profile, &path).unwrap_err();
    assert!(matches!(directory, ProfileError::Directory(_)));
    assert!(find_source::<io::Error>(&directory).is_some());
    assert_eq!(fs::read(&path).unwrap(), b"existing");
    let encode = profile::write(&profile, &mut FailOutput { on_flush: false }).unwrap_err();
    assert!(matches!(encode, ProfileError::Encode(_)));
    assert!(find_source::<serde_json::Error>(&encode).is_some());
    assert_eq!(DiagnosticReport::capture(&encode).code(), "io.broken_pipe");
    let flush = profile::write(&profile, &mut FailOutput { on_flush: true }).unwrap_err();
    assert!(matches!(flush, ProfileError::Flush(_)));
    assert_eq!(
        find_source::<io::Error>(&flush).unwrap().kind(),
        io::ErrorKind::StorageFull
    );
    assert!(logs.contents().is_empty());
    for error in [directory, encode, flush] {
        let recording = Recording {
            stop: None,
            worker: thread::spawn(move || Err(error)),
            deadline: Instant::now(),
        };
        let Err(failure) = recording.finish() else {
            panic!("expected save failure")
        };
        assert!(!format!("{failure} {failure:?}").contains("PRIVATE_"));
    }
    let text = logs.contents();
    assert_eq!(
        text.matches("operation=\"analyzer.profile\"").count(),
        3,
        "{text}"
    );
    for stage in ["profile.directory", "profile.encode", "profile.flush"] {
        assert_eq!(
            text.matches(&format!("stage=\"{stage}\"")).count(),
            1,
            "{text}"
        );
    }
    assert!(!text.contains("PRIVATE_"), "{text}");
}

#[test]
fn a_panicked_profile_worker_drops_its_sink_and_reports_once_without_the_payload() {
    let mut recorder = Recorder::default();
    let (_, _rx) = listen(&recorder, 1);
    let active = ActiveCapture {
        layer: recorder.layer.clone(),
    };
    let worker = thread::spawn(move || {
        let _active = active;
        std::panic::resume_unwind(Box::new("PRIVATE_PANIC"))
    });
    while !worker.is_finished() {
        thread::yield_now();
    }
    recorder.recording = Some(Recording {
        stop: None,
        worker,
        deadline: Instant::now(),
    });
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(logs.writer())
        .without_time()
        .with_ansi(false)
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        recorder.poll();
        recorder.poll();
    });
    assert!(recorder.layer.0.load().is_none());
    assert!(recorder.recording.is_none());
    assert!(matches!(recorder.last, Some(Err(ProfileError::Panicked))));
    let text = logs.contents();
    assert_eq!(
        text.matches("operation=\"analyzer.profile\"").count(),
        1,
        "{text}"
    );
    assert!(text.contains("profile.worker_panicked"), "{text}");
    assert!(!text.contains("PRIVATE_PANIC"), "{text}");
}
