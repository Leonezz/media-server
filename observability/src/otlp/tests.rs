use super::*;
use opentelemetry_proto::tonic::{
    collector::trace::v1::{ExportTracePartialSuccess, ExportTraceServiceRequest},
    trace::v1::Span as WireSpan,
};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    thread,
    time::Instant,
};
use tracing_subscriber::layer::SubscriberExt;

const WAIT: Duration = Duration::from_secs(5);

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
}

fn collector(
    n: usize,
    mut respond: impl FnMut(usize, TcpStream) + Send + 'static,
) -> (OtlpConfig, thread::JoinHandle<Vec<WireSpan>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint =
        crate::OtlpEndpoint::from_base(&format!("http://{}", listener.local_addr().unwrap()))
            .unwrap();
    let worker = thread::spawn(move || {
        let mut received = vec![];
        for index in 0..n {
            let deadline = Instant::now() + WAIT;
            let stream = loop {
                match listener.accept() {
                    Ok((s, _)) => break s,
                    Err(e)
                        if e.kind() == std::io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        thread::sleep(Duration::from_millis(2))
                    }
                    Err(e) => panic!("local collector did not receive a request: {e}"),
                }
            };
            // On BSD the accepted stream can inherit O_NONBLOCK.
            stream.set_nonblocking(false).unwrap();
            stream.set_read_timeout(Some(WAIT)).unwrap();
            let mut reader = BufReader::new(&stream);
            let mut length = None;
            for line in reader.by_ref().lines() {
                let line = line.unwrap();
                if line.is_empty() {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = Some(value.trim().parse::<usize>().unwrap());
                }
            }
            let mut payload = vec![0; length.unwrap()];
            reader.read_exact(&mut payload).unwrap();
            let request = ExportTraceServiceRequest::decode(payload.as_slice()).unwrap();
            received.extend(
                request
                    .resource_spans
                    .into_iter()
                    .flat_map(|r| r.scope_spans)
                    .flat_map(|s| s.spans),
            );
            respond(index, stream);
        }
        received
    });
    (
        OtlpConfig {
            endpoint,
            ..OtlpConfig::default()
        },
        worker,
    )
}

fn reply(mut stream: TcpStream, status: &str, payload: &[u8]) {
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    )
    .unwrap();
    stream.write_all(payload).unwrap();
}

fn emit() {
    let _span = tracing::info_span!(target:"yams.span","approved_probe").entered();
}

fn with_layer(telemetry: &OtlpRuntime<'_>, work: impl FnOnce()) {
    let subscriber = tracing_subscriber::registry().with(telemetry.layer());
    tracing::subscriber::with_default(subscriber, work);
}

#[test]
fn shutdown_flushes_real_spans_with_parentage_and_links_using_distinct_trace_ids() {
    let (config, worker) = collector(1, |_, stream| reply(stream, "200 OK", &[]));
    thread::scope(|scope| {
        runtime().block_on(async {
            let telemetry = OtlpRuntime::start(scope, config).await.unwrap();
            with_layer(&telemetry, || {
                let publication = {
                    let _offer = tracing::info_span!(target:"yams.span","whip.offer").entered();
                    let _register =
                        tracing::info_span!(target:"yams.span","stream.publish").entered();
                    let context = crate::PublicationTrace::capture();
                    let _private = tracing::info_span!("hidden_context").entered();
                    tracing::warn!("hidden_event");
                    thread::sleep(Duration::from_millis(5));
                    context
                };
                for _ in 0..2 {
                    let _offer = tracing::info_span!(target:"yams.span","whep.offer").entered();
                    let _subscribe =
                        tracing::info_span!(target:"yams.span","stream.subscribe").entered();
                    publication.clone().link_current();
                }
            });
            telemetry.shutdown().await.unwrap();
        })
    });
    let spans = worker.join().unwrap();
    assert_eq!(spans.len(), 6);
    assert!(spans.iter().all(|s| s.events.is_empty()));
    let publish = spans.iter().find(|s| s.name == "stream.publish").unwrap();
    let whip = spans.iter().find(|s| s.name == "whip.offer").unwrap();
    assert_eq!(publish.parent_span_id, whip.span_id);
    assert_eq!(publish.trace_id, whip.trace_id);
    assert!(publish.end_time_unix_nano - publish.start_time_unix_nano >= 4_000_000);
    let subscriptions = spans
        .iter()
        .filter(|s| s.name == "stream.subscribe")
        .collect::<Vec<_>>();
    assert_eq!(subscriptions.len(), 2);
    assert_ne!(subscriptions[0].trace_id, subscriptions[1].trace_id);
    for subscription in subscriptions {
        assert!(spans.iter().any(|s| s.name == "whep.offer"
            && s.span_id == subscription.parent_span_id
            && s.trace_id == subscription.trace_id));
        assert_ne!(subscription.trace_id, publish.trace_id);
        assert_eq!(subscription.links.len(), 1);
        assert_eq!(subscription.links[0].trace_id, publish.trace_id);
        assert_eq!(subscription.links[0].span_id, publish.span_id);
    }
}

#[test]
fn collector_rejection_and_partial_success_are_accounted_without_poisoning_subsequent_batches() {
    let (config, worker) = collector(5, |i, stream| match i {
        0 => reply(stream, "403 Forbidden", b"denied"),
        1 => reply(
            stream,
            "200 OK",
            &ExportTraceServiceResponse {
                partial_success: Some(ExportTracePartialSuccess {
                    rejected_spans: 1,
                    error_message: "limited".into(),
                }),
            }
            .encode_to_vec(),
        ),
        2 => reply(stream, "200 OK", b"\xffPRIVATE"),
        3 => reply(
            stream,
            "200 OK",
            &ExportTraceServiceResponse {
                partial_success: Some(ExportTracePartialSuccess {
                    rejected_spans: -1,
                    error_message: "PRIVATE".into(),
                }),
            }
            .encode_to_vec(),
        ),
        _ => reply(stream, "200 OK", &[]),
    });
    let stats = thread::scope(|scope| {
        runtime().block_on(async {
            let telemetry =
                OtlpRuntime::start_with_limits(scope, config, 16, 2, Duration::from_secs(2))
                    .await
                    .unwrap();
            let counts = telemetry.0.as_ref().unwrap().counts.clone();
            // Flush between attempts so each reply applies to exactly two spans.
            // The SDK snapshots each drain target before taking the next two.
            for _ in 0..5 {
                with_layer(&telemetry, || {
                    emit();
                    emit();
                });
                let provider = telemetry.0.as_ref().unwrap().provider.clone();
                let _ = tokio::task::spawn_blocking(move || provider.force_flush())
                    .await
                    .unwrap();
            }
            telemetry.shutdown().await.unwrap();
            counts.snapshot()
        })
    });
    assert_eq!(worker.join().unwrap().len(), 10);
    assert_eq!(
        stats,
        TraceExportStats {
            accepted: 3,
            failed: 7,
            rejected_requests: 1,
            ..Default::default()
        }
    );
}

#[test]
fn export_failure_logs_are_owned_by_the_batch_sampled_and_redacted() {
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);
    let counts = Counts::default();
    let sdk_error = Err(OTelSdkError::InternalFailure("PRIVATE".into()));
    counts.observe_failure(CollectorFailure::Rejected(403));
    counts.finish_export(3, &sdk_error);
    counts.observe_failure(CollectorFailure::Partial(1));
    counts.finish_export(3, &Ok(()));
    for _ in 0..5 {
        let error = CollectorFailure::Transport(std::io::Error::other("PRIVATE").into());
        assert!(yams_diagnostics::find_source::<std::io::Error>(&error).is_some());
        counts.observe_failure(error);
        counts.finish_export(3, &sdk_error);
    }
    counts.finish_export(3, &sdk_error);
    counts.finish_export(3, &Ok(()));

    assert_eq!(counts.snapshot().accepted, 5);
    assert_eq!(counts.snapshot().failed, 22);
    let lines = logs.contents();
    assert_eq!(
        lines.matches("Trace batch export lost spans").count(),
        4,
        "{lines}"
    );
    for field in [
        "otlp.rejected",
        "status=403",
        "otlp.partial",
        "failed=1",
        "otlp.transport",
        "otlp.sdk",
        "count=8",
    ] {
        assert!(lines.contains(field), "{lines}");
    }
    assert!(!lines.contains("PRIVATE"));
}

#[test]
fn impossible_rejected_count_cannot_be_reported_as_a_valid_partial_success() {
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);
    let counts = Counts::default();
    counts.observe_failure(CollectorFailure::Partial(9));
    counts.finish_export(2, &Ok(()));
    counts.finish_export(1, &Ok(()));
    assert_eq!(counts.snapshot().failed, 2);
    assert_eq!(counts.snapshot().accepted, 1);
    let lines = logs.contents();
    assert!(
        lines.contains("otlp.invalid_count") && lines.contains("rejected=9"),
        "{lines}"
    );
}

#[test]
fn dropping_runtime_releases_the_caller_before_collectors_finish() {
    let (released, wait) = std::sync::mpsc::channel();
    let (config, worker) = collector(1, move |_, stream| {
        wait.recv_timeout(Duration::from_secs(2))
            .expect("caller blocked in provider drop");
        reply(stream, "200 OK", &[]);
    });
    thread::scope(|scope| {
        runtime().block_on(async {
            let telemetry = OtlpRuntime::start(scope, config).await.unwrap();
            with_layer(&telemetry, emit);
            drop(telemetry);
            released.send(()).unwrap();
        })
    });
    assert_eq!(worker.join().unwrap().len(), 1);
}

#[test]
fn host_scope_joins_drain_even_when_the_starting_executor_is_gone() {
    let (released, wait) = std::sync::mpsc::channel();
    let (config, worker) = collector(1, move |_, stream| {
        wait.recv_timeout(WAIT)
            .expect("blocked dropping on the replacement executor");
        reply(stream, "200 OK", &[]);
    });
    let counts = thread::scope(|scope| {
        let host = runtime();
        let telemetry = host.block_on(OtlpRuntime::start(scope, config)).unwrap();
        let counts = telemetry.0.as_ref().unwrap().counts.clone();
        with_layer(&telemetry, emit);
        drop(host);
        runtime().block_on(async {
            drop(telemetry);
            released.send(()).unwrap();
        });
        counts
    });
    assert_eq!(counts.snapshot().accepted, 1);
    assert_eq!(worker.join().unwrap().len(), 1);
}

#[test]
fn already_stopped_provider_preserves_the_typed_sdk_error_without_endpoint_text() {
    thread::scope(|scope| {
        runtime().block_on(async {
            let config = OtlpConfig {
                endpoint: crate::OtlpEndpoint::from_traces(
                    "http://127.0.0.1:1/PRIVATE?auth=PRIVATE",
                )
                .unwrap(),
                ..Default::default()
            };
            let telemetry = OtlpRuntime::start(scope, config).await.unwrap();
            let provider = telemetry.0.as_ref().unwrap().provider.clone();
            tokio::task::spawn_blocking(move || provider.shutdown())
                .await
                .unwrap()
                .unwrap();
            let error = telemetry.shutdown().await.unwrap_err();
            assert!(matches!(error, ObservabilityError::OtlpShutdown(_)));
            assert!(matches!(
                yams_diagnostics::find_source::<OTelSdkError>(&error),
                Some(OTelSdkError::AlreadyShutdown)
            ));
            let report = yams_diagnostics::DiagnosticReport::capture(&error);
            assert_eq!(report.code(), "otlp.already_shutdown");
            assert!(!format!("{error:?} {error} {report}").contains("PRIVATE"));

            let disabled = OtlpRuntime::start(
                scope,
                OtlpConfig {
                    enabled: false,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            assert!(disabled.stats().is_none());
            disabled.shutdown().await.unwrap();
        })
    });
}

#[test]
fn unresponsive_collector_is_bounded_by_http_timeout() {
    let (config, worker) = collector(1, |_, stream| {
        thread::sleep(Duration::from_millis(500));
        drop(stream);
    });
    let stats = thread::scope(|scope| {
        runtime().block_on(async {
            let telemetry =
                OtlpRuntime::start_with_limits(scope, config, 2, 1, Duration::from_millis(150))
                    .await
                    .unwrap();
            let counts = telemetry.0.as_ref().unwrap().counts.clone();
            with_layer(&telemetry, emit);
            telemetry.shutdown().await.unwrap();
            counts.snapshot()
        })
    });
    assert_eq!(worker.join().unwrap().len(), 1);
    assert_eq!(
        stats,
        TraceExportStats {
            failed: 1,
            timed_out_requests: 1,
            ..Default::default()
        }
    );
}

#[test]
fn one_shutdown_deadline_cancels_the_request_and_accounts_for_the_queued_tail() {
    let (arrived, waiting) = mpsc::sync_channel(1);
    let (release, gate) = mpsc::sync_channel(1);
    let (config, worker) = collector(1, move |_, _stream| {
        arrived.send(()).unwrap();
        // The first response is withheld until after shutdown. Its request
        // must be cancelled before either queued batch can start another one.
        gate.recv_timeout(WAIT * 2).unwrap();
    });
    let stats = thread::scope(|scope| {
        runtime().block_on(async {
            let telemetry = OtlpRuntime::start_with_limits(scope, config, 4, 1, WAIT * 2)
                .await
                .unwrap();
            let counts = telemetry.0.as_ref().unwrap().counts.clone();
            with_layer(&telemetry, || {
                emit();
                waiting.recv_timeout(WAIT).unwrap();
                emit();
                emit();
            });
            assert_eq!(counts.queued.load(Relaxed), 2);
            // Expire deterministically while the first request is in flight.
            counts.drain.begin(Duration::ZERO);
            let error = telemetry.shutdown().await.unwrap_err();
            assert!(matches!(
                yams_diagnostics::find_source::<OTelSdkError>(&error),
                Some(OTelSdkError::Timeout(_))
            ));
            assert_eq!(
                yams_diagnostics::DiagnosticReport::capture(&error).code(),
                "otlp.shutdown_timeout"
            );
            release.send(()).unwrap();
            counts.snapshot()
        })
    });
    assert_eq!(worker.join().unwrap().len(), 1);
    assert_eq!(
        stats,
        TraceExportStats {
            failed: 3,
            ..Default::default()
        }
    );
}

#[test]
fn blocked_exporter_drops_overflow_without_waiting_or_losing_the_admitted_tail() {
    let (arrived, waiting) = mpsc::sync_channel(1);
    let (release, gate) = mpsc::sync_channel(1);
    let (config, worker) = collector(3, move |i, stream| {
        if i == 0 {
            arrived.send(()).unwrap();
            gate.recv_timeout(WAIT).unwrap();
        }
        reply(stream, "200 OK", &[]);
    });
    let stats = thread::scope(|scope| {
        runtime().block_on(async {
            let telemetry = OtlpRuntime::start_with_limits(scope, config, 2, 1, WAIT)
                .await
                .unwrap();
            let counts = telemetry.0.as_ref().unwrap().counts.clone();
            with_layer(&telemetry, || {
                emit();
                waiting.recv_timeout(WAIT).unwrap();
                // The collector cannot release a slot until all these calls return.
                for _ in 0..64 {
                    emit();
                }
                assert_eq!(
                    telemetry.stats().unwrap(),
                    TraceExportStats {
                        queued: 2,
                        dropped: 62,
                        ..Default::default()
                    }
                );
                release.send(()).unwrap();
            });
            telemetry.shutdown().await.unwrap();
            counts.snapshot()
        })
    });
    assert_eq!(worker.join().unwrap().len(), 3);
    assert_eq!(
        stats,
        TraceExportStats {
            accepted: 3,
            dropped: 62,
            ..Default::default()
        }
    );
}
