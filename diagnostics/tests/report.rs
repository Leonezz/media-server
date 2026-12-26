use std::{
    error::Error,
    fmt, io,
    sync::atomic::{AtomicUsize, Ordering},
};

use yams_diagnostics::{
    ContextError, Diagnostic, DiagnosticReport, FailureSink, MAX_CHAIN_DEPTH, MAX_FIELDS,
    MAX_PROPAGATION_SITES, ResultExt, SourceLocation, Value, causes, find_source, frame, reason,
};

#[test]
fn standard_io_failures_are_classified_without_exposing_custom_messages() {
    use std::io::ErrorKind;

    for (kind, code) in [
        (ErrorKind::NotADirectory, "io.not_a_directory"),
        (ErrorKind::IsADirectory, "io.is_a_directory"),
        (ErrorKind::ReadOnlyFilesystem, "io.read_only_filesystem"),
        (ErrorKind::QuotaExceeded, "io.quota_exceeded"),
        (ErrorKind::HostUnreachable, "io.host_unreachable"),
        (ErrorKind::WouldBlock, "io.would_block"),
        (ErrorKind::Unsupported, "io.unsupported"),
        (ErrorKind::Other, "io.failure"),
    ] {
        let error = io::Error::new(kind, "PRIVATE_PATH");
        let report = DiagnosticReport::capture(&error).with_fallback(error.diagnostic().unwrap());
        assert_eq!(report.to_string(), code);
    }
}

#[test]
fn standard_wrappers_preserve_each_context_once() {
    fn inner() -> ContextError {
        ContextError::with_frame(
            Private("cause"),
            frame!("read").with_reason(reason!("io.eof")),
        )
    }
    assert_eq!(inner().diagnostic_or("fallback").code(), "io.eof");
    let boxed = Box::new(inner());
    let shared = std::sync::Arc::new(inner());
    let io = io::Error::other(inner());
    for wrapper in [&boxed as &dyn Error, &shared, &io] {
        let report = DiagnosticReport::capture(wrapper);
        assert_eq!(report.code(), "io.eof", "lost frame through {wrapper:?}");
        assert_eq!(report.frames().len(), 1);
    }
    let nested = ContextError::new(boxed);
    assert!(nested.diagnostic().is_none());
    assert_eq!(nested.diagnostic_or("fallback").code(), "fallback");
    let report = DiagnosticReport::capture(&nested).with_fallback(reason!("outer"));
    assert_eq!(report.frames().len(), 2);
    assert_eq!(report.code(), "io.eof");
    let wrapped = io::Error::other(Box::new(Private("cause")));
    assert_eq!(find_source::<Private>(&wrapped).unwrap().0, "cause");
    let report = DiagnosticReport::capture(&wrapped).with_fallback(reason!("outer"));
    assert_eq!(report.code(), "outer");
    assert!(report.frames().is_empty());
}

struct Private(&'static str);

impl fmt::Display for Private {
    fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
        panic!("source Display must never be called");
    }
}

impl fmt::Debug for Private {
    fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
        panic!("source Debug must never be called");
    }
}

impl Error for Private {}

impl Diagnostic for Private {
    fn diagnostic(&self) -> Option<yams_diagnostics::Reason> {
        None
    }
}

#[test]
fn a_missing_projection_preserves_the_source_and_allows_an_outer_fallback() {
    let error = Err::<(), _>(Private("PRIVATE"))
        .diagnose(|e| e)
        .unwrap_err();
    assert_eq!(find_source::<Private>(&error).unwrap().0, "PRIVATE");
    let report = DiagnosticReport::capture(&error).with_fallback(reason!("unknown.failure"));
    assert_eq!(report.frames().len(), 1);
    assert_eq!(report.code(), "unknown.failure");
    assert!(!format!("{error:?} {report}").contains("PRIVATE"));
}

#[test]
fn recurring_failures_are_counted_per_owner_and_sampled() {
    let mut failures = yams_diagnostics::FailureCount::default();
    let samples: Vec<_> = (0..10).filter_map(|_| failures.record()).collect();
    assert_eq!(samples, [1, 2, 4, 8]);
    assert_eq!(failures.total(), 10);
    assert_eq!(yams_diagnostics::FailureCount::default().record(), Some(1));
}

#[test]
fn tracing_owner_records_once_and_disabled_events_skip_capture() {
    use std::sync::{Arc, Mutex};
    use yams_diagnostics::log_failure;

    struct Writer(Arc<Mutex<Vec<u8>>>);
    impl io::Write for Writer {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let bytes = Arc::new(Mutex::new(Vec::new()));
    let buffer = bytes.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || Writer(buffer.clone()))
        .finish();
    let captures = AtomicUsize::new(0);
    let err = ContextError::with_frame(
        Private("PRIVATE_INPUT"),
        frame!("read").with_reason(reason!("io.eof")),
    );
    let get_error = || {
        captures.fetch_add(1, Ordering::Relaxed);
        &err
    };
    tracing::subscriber::with_default(subscriber, || {
        log_failure!(
            DEBUG,
            "session.close",
            get_error(),
            reason!("disconnect"),
            "disconnected"
        );
        log_failure!(
            WARN,
            "session.read",
            get_error(),
            reason!("session.io"),
            "read failed",
            session_id = 42
        );
    });
    assert_eq!(captures.load(Ordering::Relaxed), 1);
    let output = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
    assert_eq!(output.lines().count(), 1);
    for token in [
        "operation=\"session.read\"",
        "code=\"io.eof\"",
        "session_id=42",
        "truncated=false",
        "read failed",
    ] {
        assert!(output.contains(token), "{output}");
    }
    assert!(!output.contains("PRIVATE_"));
}

#[test]
fn formatting_and_recording_never_touch_private_sources() {
    #[derive(Default)]
    struct Counter(AtomicUsize);

    impl FailureSink for Counter {
        fn record(&self, report: &DiagnosticReport) {
            assert_eq!(report.code(), "io.timeout");
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    const SECRET: &str = "https://alice:pwd@example.invalid/in?sig=private";
    let sink = Counter::default();
    let source = Private(SECRET);
    assert!(DiagnosticReport::attached_reason(&source).is_none());
    let bare = DiagnosticReport::capture(&source);
    assert_eq!(bare.to_string(), "unclassified");
    let inner = ContextError::with_frame(
        source,
        frame!("net.read", attempt = 2_u8).with_reason(reason!("io.timeout", timeout_ms = 500)),
    );
    let cause = inner.source().unwrap().downcast_ref::<Private>().unwrap();
    assert_eq!(cause.0, SECRET);
    let outer = ContextError::with_frame(
        inner,
        frame!("client.connect").with_reason(reason!("client.failed")),
    );
    let report = DiagnosticReport::capture(&outer);
    assert_eq!(DiagnosticReport::attached_reason(&outer), report.reason());
    assert!(!format!("{outer:?} {outer}").contains(SECRET));
    drop(outer);

    let rendered = format!("{report} {report:#?}");
    assert!(!rendered.contains(SECRET));
    assert!(rendered.starts_with("io.timeout timeout_ms=500 -> client.connect at "));
    assert!(rendered.contains("net.read attempt=2"));
    assert_eq!(report.frames()[0].reason().unwrap().code(), "client.failed");
    assert_eq!(sink.0.load(Ordering::Relaxed), 0);
    sink.record(&report);
    assert_eq!(sink.0.load(Ordering::Relaxed), 1);
}

#[test]
fn fields_are_bounded_and_invalid_labels_cannot_inject_log_lines() {
    let fields = frame!(
        "decode",
        a = true,
        b = -3_i16,
        c = 7_usize,
        d = "avc",
        e = 5,
        f = 6,
        g = 7,
        h = 8,
    );
    assert_eq!(fields.fields().len(), MAX_FIELDS);
    assert!(!fields.truncated());
    assert_eq!(fields.fields()[0].value, Value::Bool(true));
    assert_eq!(fields.fields()[1].value, Value::Signed(-3));
    assert_eq!(fields.fields()[2].value, Value::Unsigned(7));
    let overflow = fields.field("extra", 9);
    assert_eq!(overflow.fields().len(), MAX_FIELDS);
    assert!(overflow.truncated());

    let frame = frame!(
        "bad\noperation",
        codec = "avc",
        codec = "hevc",
        url = "https://signed?secret"
    )
    .with_reason(reason!("wire.invalid", detail = "unsafe\nline"));
    let link = ContextError::with_frame(Private("cause"), frame);
    let report = DiagnosticReport::capture(&link);
    assert!(report.truncated());
    assert_eq!(report.frames()[0].fields().len(), 1);
    assert_eq!(report.frames()[0].fields()[0].value, Value::Label("avc"));
    assert!(report.reason().unwrap().fields().is_empty());
    let text = report.to_string();
    assert!(!text.contains(['\n', '?']));
    assert!(!text.contains("secret"));
    assert!(text.ends_with("[truncated]"));
}

#[test]
fn cyclic_and_long_source_chains_terminate_at_the_budget() {
    #[derive(Debug)]
    struct Cycle(AtomicUsize);

    impl fmt::Display for Cycle {
        fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
            unreachable!()
        }
    }

    impl Error for Cycle {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Some(self)
        }
    }

    let cycle = Cycle(AtomicUsize::new(0));
    let report = DiagnosticReport::capture(&cycle);
    assert!(report.truncated());
    assert!(cycle.0.load(Ordering::Relaxed) <= MAX_CHAIN_DEPTH);
    assert_eq!(causes(&cycle).count(), MAX_CHAIN_DEPTH);

    let mut error = ContextError::new(io::Error::from(io::ErrorKind::BrokenPipe));
    for _ in 2..MAX_CHAIN_DEPTH {
        error = ContextError::new(error);
    }
    assert!(!DiagnosticReport::capture(&error).truncated());
    let report = DiagnosticReport::capture(&ContextError::new(error));
    assert!(report.truncated());
    assert_eq!(report.frames().len(), MAX_CHAIN_DEPTH);
}

#[test]
fn same_type_sites_are_bounded_and_keep_the_first_boundary() {
    let first = line!() + 1;
    let mut result: Result<(), _> = Err(ContextError::new(Private("cause")));
    for _ in 0..MAX_PROPAGATION_SITES {
        result = result.here();
    }
    assert!(!result.as_ref().unwrap_err().context().truncated());
    let error = result.here().unwrap_err();
    let report = DiagnosticReport::capture(&error);
    assert_eq!(report.frames().len(), 1);
    assert!(report.truncated());
    assert_eq!(report.frames()[0].location().line(), first);
    assert_eq!(
        report.frames()[0].propagation().len(),
        MAX_PROPAGATION_SITES
    );
    assert!(error.source().unwrap().is::<Private>());
}

#[test]
fn errors_cross_threads_and_leaf_constructors_can_forward_the_caller() {
    #[track_caller]
    const fn leaf() -> SourceLocation {
        SourceLocation::caller()
    }

    let line = line!() + 1;
    let location = leaf();
    assert_eq!(location.line(), line);
    let reason = reason!("wire.eof").with_origin(location);
    let frame = frame!("codec.decode").with_reason(reason);
    let wrap_line = line!() + 1;
    let error = ContextError::with_frame(Private("cause"), frame);
    let report = std::thread::spawn(move || {
        assert!(error.source().unwrap().is::<Private>());
        DiagnosticReport::capture(&error)
    })
    .join()
    .unwrap();
    assert_eq!(report.frames().len(), 1);
    assert_eq!(report.reason().unwrap().origin(), Some(location));
    assert_eq!(report.frames()[0].location().line(), wrap_line);
    assert!(
        report
            .to_string()
            .contains(&format!("wire.eof at {location}"))
    );
}

#[test]
fn recurring_io_failures_restart_sampling_without_losing_the_total() {
    use std::time::{Duration, Instant};
    let start = Instant::now();
    let mut failures = yams_diagnostics::FailureCount::default();
    let burst: Vec<_> = (0..10).filter_map(|_| failures.record_at(start)).collect();
    assert_eq!(burst, [1, 2, 4, 8]);
    assert_eq!(failures.record_at(start + Duration::from_secs(59)), None);
    let next = start + Duration::from_secs(60);
    assert_eq!(failures.record_at(next), Some(12));
    assert_eq!(failures.record_at(start), Some(13));
    assert_eq!(failures.record_at(next), None);
    assert_eq!(
        failures.record_at(next + Duration::from_secs(600)),
        Some(15)
    );
    assert_eq!(failures.total(), 15);
}
