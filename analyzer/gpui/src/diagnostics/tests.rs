use std::fs;

use analyzer_app::{AppCommand, DecodeGen, SessionId};
use analyzer_core::{AnalysisSession, FrameKind};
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
        AnalysisSession::from_bytes("test.flv", build_decodable_demo_flv_bytes(), None).unwrap(),
    );
    let key = DecodeKey {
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
            let mut queue = DecodeQueue::default();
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
