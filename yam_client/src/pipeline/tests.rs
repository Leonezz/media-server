use super::*;
use crate::{
    cli::SyntheticArgs,
    pipeline::{
        sinks::{mp4::spawn_mp4_file_sink, stats::spawn_stats_sink},
        sources::synthetic::spawn_synthetic_source,
    },
    tap::ClientTap,
};

#[test]
fn moq_detail_reports_the_first_late_location_without_inventing_a_subgroup() {
    use moq_client::{
        MoqSessionReport,
        engine::{MoqLateObject, MoqSetupProgress, MoqStandardTrackKind},
    };
    use moq_formats::primitives::{GroupId, Location, ObjectId, SubgroupId, TrackAlias};

    let publisher = moq_detail(&MoqSessionReport {
        setup_progress: MoqSetupProgress::PublishReady,
        ..Default::default()
    });
    assert_eq!(publisher["moq"]["late_objects"], 0);
    assert!(publisher["moq"]["first_late_object"].is_null());
    for subgroup in [None, Some(SubgroupId(0)), Some(SubgroupId(3))] {
        let pull = moq_detail(&MoqSessionReport {
            setup_progress: MoqSetupProgress::Subscribed,
            late_objects: 2,
            first_late_object: Some(MoqLateObject {
                track: Some(MoqStandardTrackKind::Video),
                alias: TrackAlias(8),
                location: Location {
                    group: GroupId(12),
                    object: ObjectId(34),
                },
                subgroup,
                newer_group: GroupId(15),
            }),
            ..Default::default()
        });
        assert_eq!(pull["moq"]["late_objects"], 2);
        assert_eq!(
            pull["moq"]["first_late_object"],
            serde_json::json!({
                "track": "video", "alias": 8, "group": 12, "object": 34,
                "subgroup": subgroup.map(|id| id.0), "newer_group": 15,
            })
        );
    }
}

#[tokio::test(start_paused = true)]
async fn scheduled_controls_stay_with_the_session_on_error_backpressure_and_drop() {
    let (tx, mut rx) = mpsc::channel(1);
    let start = tokio::time::Instant::now();
    let delay = Duration::from_millis;
    let failure = async {
        assert_eq!(rx.recv().await, Some(1));
        assert_eq!(start.elapsed(), delay(10));
        assert_eq!(rx.recv().await, Some(2));
        assert_eq!(start.elapsed(), delay(20));
        Err::<(), _>(ClientError::Timeout("protocol"))
    };
    let controls = vec![(delay(60_000), 3), (delay(20), 2), (delay(10), 1)];
    let result = with_controls(failure, tx, controls).await;
    assert!(matches!(result, Err(ClientError::Timeout("protocol"))));
    assert!(rx.is_closed());
    assert_eq!(rx.recv().await, None);
    assert_eq!(start.elapsed(), delay(20));

    let (tx, mut rx) = mpsc::channel(1);
    tx.try_send(1).unwrap();
    let run = with_controls(std::future::pending::<()>(), tx, vec![(Duration::ZERO, 2)]);
    assert!(tokio::time::timeout(delay(10), run).await.is_err());
    assert!(rx.is_closed());
    assert_eq!(rx.recv().await, Some(1));
    assert_eq!(rx.recv().await, None);

    let (tx, rx) = mpsc::channel(1);
    drop(rx);
    let finish = async {
        tokio::time::sleep(delay(100)).await;
        42
    };
    assert_eq!(with_controls(finish, tx, vec![(delay(10), 1)]).await, 42);
}

fn capture_gap(tap: &mut ClientTap) {
    let ClientTap::Jsonl(tap) = tap else {
        panic!("missing capture")
    };
    use client_utils::tap::{TapEvent, TapQosEvent, TapRtpSource, TapUnitId, WireTap};

    tap.on_event(
        std::time::Instant::now(),
        TapEvent::Qos(TapQosEvent::SequenceGap {
            source: TapRtpSource {
                negotiation: None,
                unit: TapUnitId(12),
                track_key: 8,
                media_ssrc: Some(17),
                generation: Some(TapUnitId(10)),
            },
            expected_seq: 1,
            actual_seq: 2,
        }),
    );
}

#[tokio::test]
async fn capture_write_failure_stops_a_live_source_and_keeps_the_original_recording() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("PRIVATE.jsonl");
    std::fs::write(&path, b"old").unwrap();
    let supervisor = TapRecording::read_only(&path, 1);
    let mut tap = supervisor.producer();
    let cancel = CancellationToken::new();
    let stop = cancel.child_token();
    let worker_stop = stop.clone();
    let (tx, rx) = mpsc::channel(1);
    let source = MediaSourceHandle {
        stop,
        rx,
        capabilities: Default::default(),
        task: tokio::spawn(async move {
            capture_gap(&mut tap);
            capture_gap(&mut tap);
            worker_stop.cancelled().await;
            capture_gap(&mut tap);
            drop(tx);
            Ok(SourceReport::default())
        }),
    };
    let task = source.task.abort_handle();
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        run_with_tap(
            source,
            vec![spawn_stats_sink("stats")],
            None,
            None,
            cancel,
            supervisor,
        ),
    )
    .await
    .expect("write failure must wake an idle pipeline");
    let error = result.unwrap_err();
    assert!(matches!(error, ClientError::TapWrite(_)));
    let io = yams_diagnostics::find_source::<std::io::Error>(&error).unwrap();
    assert!(io.raw_os_error().is_some(), "{io}");
    let message = error.public_message();
    assert!(
        message.contains("tap.write") && message.contains("records_completed=0"),
        "{message}"
    );
    assert!(!message.contains("PRIVATE"));
    assert!(task.is_finished());
    assert_eq!(std::fs::read(&path).unwrap(), b"old");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn capture_flush_failure_is_reported_once_and_never_masks_the_source_error() {
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("PRIVATE.jsonl");
    std::fs::write(&path, b"old").unwrap();
    for fail_source in [false, true] {
        let tap = TapRecording::read_only(&path, 4096);
        capture_gap(&mut tap.producer());
        let cancel = CancellationToken::new();
        let (tx, rx) = mpsc::channel(1);
        drop(tx);
        let source = MediaSourceHandle {
            stop: cancel.child_token(),
            rx,
            capabilities: Default::default(),
            task: tokio::spawn(async move {
                if fail_source {
                    Err(ClientError::Timeout("input"))
                } else {
                    Ok(SourceReport::default())
                }
            }),
        };
        let error = run_with_tap(
            source,
            vec![spawn_stats_sink("stats")],
            None,
            None,
            cancel,
            tap,
        )
        .await
        .unwrap_err();
        let message = if fail_source {
            assert!(matches!(error, ClientError::Timeout("input")));
            let message = logs.contents();
            assert_eq!(
                message.matches("client.tap_cleanup").count(),
                1,
                "{message}"
            );
            message
        } else {
            assert!(matches!(error, ClientError::TapFinish(_)));
            assert!(
                yams_diagnostics::find_source::<std::io::Error>(&error)
                    .unwrap()
                    .raw_os_error()
                    .is_some()
            );
            assert!(logs.contents().is_empty());
            error.public_message()
        };
        for field in ["tap.finish", "records=1", "recording.flush"] {
            assert!(message.contains(field), "{message}");
        }
        assert!(!message.contains("PRIVATE"));
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}

#[tokio::test]
async fn join_failure_keeps_the_typed_cause_but_not_the_panic_text() {
    let task = tokio::spawn(async {
        panic!("PRIVATE_PANIC");
        #[allow(unreachable_code)]
        Ok::<(), ClientError>(())
    });
    let error = join_result(task.await).unwrap_err();
    let join = yams_diagnostics::find_source::<tokio::task::JoinError>(&error).unwrap();
    assert!(join.is_panic());
    let message = error.public_message();
    assert!(message.contains("panic=true"));
    assert!(!format!("{error:?} {message}").contains("PRIVATE_"));
}

async fn close_sink(
    sink: MediaSinkHandle,
    cancel: &CancellationToken,
) -> ClientResult<SinkCompletion> {
    let (tx, done) = sink.split(cancel);
    drop(tx);
    done.await
}

#[test]
fn queued_recordings_and_capture_require_a_live_commit_owner() {
    use std::{fs, io::Write};

    use tokio::sync::oneshot;

    use super::sinks::recording::StagedRecording;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("out.mp4");
        let capture = dir.path().join("events.jsonl");
        fs::write(&media, b"old media").unwrap();
        fs::write(&capture, b"old capture").unwrap();
        let caller = CancellationToken::new();

        for abandon in [true, false] {
            let mut staged = StagedRecording::open(media.clone()).unwrap();
            staged.writer.write_all(b"new media").unwrap();
            let recording =
                SinkCompletion::Prepared(staged.finish().unwrap(), SinkReport::default());
            let tap = crate::tap::PreparedTap::stage(Some(&capture))
                .unwrap()
                .start()
                .unwrap();
            capture_gap(&mut tap.producer());
            let tap = tap.finish().await.unwrap();

            // Occupy the only blocking thread so the commit is definitely
            // queued when we drop the future or choose to keep waiting.
            let (entered, ready) = oneshot::channel();
            let (release, wait) = oneshot::channel();
            let blocker = tokio::task::spawn_blocking(move || {
                entered.send(()).unwrap();
                wait.blocking_recv().unwrap();
            });
            ready.await.unwrap();
            let mut pending = Box::pin(finish_sinks(vec![recording], true, caller.clone(), tap));
            assert!(futures::poll!(&mut pending).is_pending());
            if abandon {
                drop(pending);
                release.send(()).unwrap();
                // This barrier runs behind the detached commit on the same thread.
                tokio::task::spawn_blocking(|| {}).await.unwrap();
                assert_eq!(fs::read(&media).unwrap(), b"old media");
                assert_eq!(fs::read(&capture).unwrap(), b"old capture");
            } else {
                release.send(()).unwrap();
                assert_eq!(pending.await.unwrap().len(), 1);
                assert_eq!(fs::read(&media).unwrap(), b"new media");
                let record: serde_json::Value =
                    serde_json::from_slice(&fs::read(&capture).unwrap()).unwrap();
                assert!(record["event"].as_str().unwrap().contains("SequenceGap"));
                assert_eq!(record["unit"], 12);
                assert_eq!(record["generation"], 10);
                assert_eq!(record["track_key"], 8);
                assert_eq!(record["media_ssrc"], 17);
            }
            blocker.await.unwrap();
            assert!(!caller.is_cancelled());
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
        }
    });
}

#[tokio::test]
async fn cancellation_after_eof_before_last_sink_finishes_preserves_recording() {
    cancel_during_drain(None).await;
}

#[tokio::test]
async fn cancellation_after_frame_limit_still_preserves_recording() {
    cancel_during_drain(Some(2)).await;
}

#[tokio::test(start_paused = true)]
async fn explicit_cancellation_stops_a_connecting_sink_even_when_its_control_queue_is_full() {
    let cancel = CancellationToken::new();
    let hard_cancel = CancellationToken::new();
    let (ctrl_tx, _ctrl_rx) = mpsc::channel(1);
    ctrl_tx.try_send(()).unwrap();
    let _bridge = spawn_cancel_bridge(cancel.clone(), hard_cancel.clone(), ctrl_tx, ());
    let (tx, _rx) = mpsc::channel(1);
    let sink = MediaSinkHandle {
        tx: tx.into(),
        kind: SinkKind::Network {
            abort: CancellationToken::new(),
        },
        task: tokio::spawn(async move {
            hard_cancel.cancelled().await;
            Err(client_utils::errors::ClientUtilsError::Cancelled.into())
        }),
    };
    cancel.cancel();
    let result = tokio::time::timeout(Duration::from_secs(3), close_sink(sink, &cancel))
        .await
        .expect("network shutdown must be bounded");
    assert!(matches!(
        result,
        Err(ClientError::ClientUtils(
            client_utils::errors::ClientUtilsError::Cancelled
        ))
    ));
}

#[tokio::test(start_paused = true)]
async fn network_eof_closes_input_immediately_and_waits_for_protocol_completion() {
    let cancel = CancellationToken::new();
    let (tx, mut rx) = mpsc::channel(4);
    for timestamp_nano in 0..4 {
        tx.try_send(MediaFrame::Metadata {
            timestamp_nano,
            metadata: Default::default(),
        })
        .unwrap();
    }
    let sink = MediaSinkHandle {
        tx: tx.into(),
        kind: SinkKind::Network {
            abort: CancellationToken::new(),
        },
        task: tokio::spawn(async move {
            assert!(rx.is_closed());
            for _ in 0..4 {
                tokio::time::sleep(Duration::from_millis(750)).await;
                assert!(rx.recv().await.is_some());
            }
            assert!(rx.recv().await.is_none());
            tokio::time::sleep(Duration::from_millis(750)).await;
            Ok(SinkCompletion::Complete(SinkReport::default()))
        }),
    };
    close_sink(sink, &cancel).await.unwrap();
    assert!(!cancel.is_cancelled());
}

#[tokio::test(start_paused = true)]
async fn cancellation_aborts_and_reaps_an_unresponsive_protocol() {
    let cancel = CancellationToken::new();
    let (tx, rx) = mpsc::channel(1);
    let observer = tx.clone();
    let sink = MediaSinkHandle {
        tx: tx.into(),
        kind: SinkKind::Network {
            abort: CancellationToken::new(),
        },
        task: tokio::spawn(async move {
            let _rx = rx;
            std::future::pending().await
        }),
    };
    cancel.cancel();
    assert!(matches!(
        close_sink(sink, &cancel).await,
        Err(ClientError::Timeout("stopping network output"))
    ));
    assert!(observer.is_closed());
}

#[tokio::test(start_paused = true)]
async fn reaching_frame_limit_allows_network_confirmation() {
    let cancel = CancellationToken::new();
    let (_tx, rx) = mpsc::channel(1);
    let source = MediaSourceHandle {
        rx,
        stop: cancel.child_token(),
        capabilities: Default::default(),
        task: tokio::spawn(async { Ok(SourceReport::default()) }),
    };
    let (tx, mut rx) = mpsc::channel(1);
    let sink = MediaSinkHandle {
        tx: tx.into(),
        kind: SinkKind::Network {
            abort: CancellationToken::new(),
        },
        task: tokio::spawn(async move {
            assert!(rx.recv().await.is_none());
            tokio::time::sleep(Duration::from_secs(3)).await;
            Ok(SinkCompletion::Complete(SinkReport::default()))
        }),
    };
    run_fanout_pump(source, vec![sink], None, Some(0), cancel.clone())
        .await
        .unwrap();
    assert!(!cancel.is_cancelled());
}

// Park the pump in reserve(), then make the stop and the channel close
// visible in the same poll, as a protocol responding to Stop can do.
async fn close_during_reservation(
    stop: bool,
    outcome: ClientResult<()>,
) -> ClientResult<PipelineReport> {
    let cancel = CancellationToken::new();
    let frame = MediaFrame::Metadata {
        timestamp_nano: 0,
        metadata: Default::default(),
    };
    let (input, rx) = mpsc::channel(1);
    input.try_send(frame.clone()).unwrap();
    let source = MediaSourceHandle {
        rx,
        stop: cancel.child_token(),
        capabilities: Default::default(),
        task: tokio::spawn(async { Ok(SourceReport::default()) }),
    };
    let (tx, output) = mpsc::channel(1);
    tx.try_send(frame).unwrap();
    let sink = MediaSinkHandle {
        tx: tx.into(),
        kind: SinkKind::Network {
            abort: CancellationToken::new(),
        },
        task: tokio::spawn(async move {
            outcome?;
            Ok(SinkCompletion::Complete(SinkReport::default()))
        }),
    };
    let pump = run_fanout_pump(source, vec![sink], None, None, cancel.clone());
    tokio::pin!(pump);
    assert!(futures::poll!(&mut pump).is_pending());
    assert_eq!(input.capacity(), 1);
    if stop {
        cancel.cancel();
    }
    drop(output);
    pump.await
}

#[tokio::test]
async fn requested_stop_during_reservation_is_not_an_unexpected_sink_close() {
    for _ in 0..32 {
        close_during_reservation(true, Ok(())).await.unwrap();
    }
}

#[tokio::test]
async fn unexpected_sink_close_and_protocol_failure_survive_shutdown() {
    assert!(matches!(
        close_during_reservation(false, Ok(())).await,
        Err(ClientError::SinkClosed)
    ));
    assert!(matches!(
        close_during_reservation(true, Err(ClientError::Timeout("publish drain"))).await,
        Err(ClientError::Timeout("publish drain"))
    ));
}

async fn cancel_during_drain(max_frames: Option<u64>) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("out.mp4");
    std::fs::write(&path, b"old").unwrap();
    let cancel = CancellationToken::new();
    let recording = spawn_mp4_file_sink(path.clone(), cancel.clone());
    let input_stop = CancellationToken::new();
    let mut source = spawn_synthetic_source(SyntheticArgs::default(), input_stop.clone()).unwrap();
    let (tx, rx) = mpsc::channel(8);
    for _ in 0..6 {
        tx.send(source.rx.recv().await.unwrap()).await.unwrap();
    }
    input_stop.cancel();
    drop(source.rx);
    source.task.await.unwrap().unwrap();
    drop(tx);
    let source = MediaSourceHandle {
        stop: cancel.child_token(),
        rx,
        capabilities: Default::default(),
        task: tokio::spawn(async { Ok(SourceReport::default()) }),
    };
    // A sibling only finishes after the pump has closed all senders.
    let mut sibling = spawn_stats_sink("stats");
    let external = cancel.clone();
    sibling.task = tokio::spawn(async move {
        let result = sibling.task.await.unwrap();
        external.cancel();
        result
    });
    let result = run_fanout_pump(source, vec![recording, sibling], None, max_frames, cancel).await;
    assert_eq!(std::fs::read(&path).unwrap(), b"old");
    assert!(result.is_err());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[tokio::test(start_paused = true)]
async fn source_failure_immediately_aborts_sibling_push_sinks_and_preserves_root_cause() {
    let cancel = CancellationToken::new();
    let (src_tx, src_rx) = mpsc::channel(4);
    src_tx
        .try_send(MediaFrame::Metadata {
            timestamp_nano: 0,
            metadata: Default::default(),
        })
        .unwrap();
    drop(src_tx);
    let source = MediaSourceHandle {
        stop: cancel.child_token(),
        rx: src_rx,
        capabilities: Default::default(),
        task: tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            Err(ClientError::InvalidArgument("upstream pull broke".into()))
        }),
    };

    let sent_graceful_eof = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let eof_flag = sent_graceful_eof.clone();
    let hard_abort = CancellationToken::new();
    let sink_abort = hard_abort.clone();
    let (sink_tx, mut sink_rx) = mpsc::channel(4);
    let push_sink = MediaSinkHandle {
        tx: sink_tx.into(),
        kind: SinkKind::Network { abort: hard_abort },
        task: tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = sink_abort.cancelled() => {
                        return Err(rtmp_client::errors::RtmpClientError::ClientUtils(
                            client_utils::errors::ClientUtilsError::Cancelled,
                        )
                        .into());
                    }
                    maybe = sink_rx.recv() => {
                        if maybe.is_none() {
                            eof_flag.store(true, std::sync::atomic::Ordering::Release);
                            return Ok(SinkCompletion::Complete(SinkReport::default()));
                        }
                    }
                }
            }
        }),
    };

    let err = run_fanout_pump(source, vec![push_sink], None, None, cancel.clone())
        .await
        .expect_err("source failure must fail pipeline");
    assert!(
        !sent_graceful_eof.load(std::sync::atomic::Ordering::Acquire),
        "sibling network push sink must NOT send graceful protocol EOF when source failed"
    );
    assert!(
        matches!(err, ClientError::InvalidArgument(ref msg) if msg == "upstream pull broke"),
        "expected primary source error, got {err:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn sink_failure_aborts_earlier_indexed_sibling_and_preserves_non_cancelled_error() {
    for (failing_sink_returns_err, live_source) in [(true, false), (true, true), (false, true)] {
        let cancel = CancellationToken::new();
        let (src_tx, src_rx) = mpsc::channel(4);
        for i in 0..2 {
            src_tx
                .try_send(MediaFrame::Metadata {
                    timestamp_nano: i,
                    metadata: Default::default(),
                })
                .unwrap();
        }
        let mut held_src_tx = live_source.then_some(src_tx);
        let stop = cancel.child_token();
        let stop_wait = stop.clone();
        let source = MediaSourceHandle {
            stop,
            rx: src_rx,
            capabilities: Default::default(),
            task: tokio::spawn(async move {
                if let Some(tx) = held_src_tx.take() {
                    stop_wait.cancelled().await;
                    drop(tx);
                }
                Ok(SourceReport::default())
            }),
        };

        // Sink 0 (index 0): innocent network push sink that returns wrapped Cancelled when aborted
        let sent_clean_eof = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let clean_flag = sent_clean_eof.clone();
        let hard_abort = CancellationToken::new();
        let sink0_abort = hard_abort.clone();
        let (tx0, mut rx0) = mpsc::channel(4);
        let sink0 = MediaSinkHandle {
            tx: tx0.into(),
            kind: SinkKind::Network { abort: hard_abort },
            task: tokio::spawn(async move {
                loop {
                    tokio::select! {
                        biased;
                        _ = sink0_abort.cancelled() => {
                            return Err(cmaf_client::errors::CmafClientError::ClientUtils(
                                client_utils::errors::ClientUtilsError::Cancelled,
                            )
                            .into());
                        }
                        maybe = rx0.recv() => {
                            if maybe.is_none() {
                                tokio::time::sleep(Duration::from_secs(2)).await;
                                if sink0_abort.is_cancelled() {
                                    return Err(cmaf_client::errors::CmafClientError::ClientUtils(
                                        client_utils::errors::ClientUtilsError::Cancelled,
                                    )
                                    .into());
                                }
                                clean_flag.store(true, std::sync::atomic::Ordering::Release);
                                return Ok(SinkCompletion::Complete(SinkReport::default()));
                            }
                        }
                    }
                }
            }),
        };

        // WHIP drops its input before waiting for DELETE. A live source must
        // stop immediately, but the failing worker still owns that cleanup.
        let (tx1, mut rx1) = mpsc::channel(4);
        let closing = CancellationToken::new();
        let sink1 = MediaSinkHandle {
            tx: tx1.into(),
            kind: SinkKind::Network {
                abort: closing.clone(),
            },
            task: tokio::spawn(async move {
                rx1.recv().await.unwrap();
                drop(rx1);
                if failing_sink_returns_err {
                    tokio::select! {
                        biased;
                        () = closing.cancelled() => return Err(client_utils::errors::ClientUtilsError::Cancelled.into()),
                        () = tokio::time::sleep(Duration::from_millis(20)) => {}
                    }
                    Err(ClientError::Timeout("publish drain"))
                } else {
                    Ok(SinkCompletion::Complete(SinkReport::default()))
                }
            }),
        };

        let err = run_fanout_pump(source, vec![sink0, sink1], None, None, cancel)
            .await
            .expect_err("failing sink must fail pipeline");
        assert!(
            !sent_clean_eof.load(std::sync::atomic::Ordering::Acquire),
            "innocent sibling push sink must abort instead of completing graceful EOF"
        );
        if failing_sink_returns_err {
            assert!(
                matches!(err, ClientError::Timeout("publish drain")),
                "Sink 0's Cancelled error must not overwrite Sink 1's Timeout: {err:?}"
            );
        } else {
            assert!(
                matches!(err, ClientError::SinkClosed),
                "Sink 0's Cancelled error must not overwrite unexpected close: {err:?}"
            );
        }
    }
}

#[tokio::test]
async fn zero_frame_external_cancellation_with_recording_sink_returns_err_cancelled() {
    let dir = tempfile::tempdir().unwrap();
    let out_mp4 = dir.path().join("zero_cancelled.mp4");
    let cancel = CancellationToken::new();
    let (_src_tx, src_rx) = mpsc::channel(4);
    let stop = cancel.child_token();
    let stop_wait = stop.clone();
    let source = MediaSourceHandle {
        stop,
        rx: src_rx,
        capabilities: Default::default(),
        task: tokio::spawn(async move {
            stop_wait.cancelled().await;
            Ok(SourceReport::default())
        }),
    };
    let stats = spawn_stats_sink("stats");
    let recording = spawn_mp4_file_sink(out_mp4.clone(), cancel.clone());
    cancel.cancel();

    let err = run_fanout_pump(source, vec![stats, recording], None, None, cancel)
        .await
        .expect_err("externally cancelled recording with 0 frames must return Err(Cancelled)");
    assert!(err.is_cancelled(), "expected Cancelled error, got {err:?}");
    assert!(!out_mp4.exists());
}

fn metadata() -> MediaFrame {
    MediaFrame::Metadata {
        timestamp_nano: 0,
        metadata: Default::default(),
    }
}

#[tokio::test]
async fn oversized_recording_frame_never_reaches_a_previously_reserved_sibling() {
    use client_utils::errors::ClientUtilsError;
    use media_core::{
        TimedStreamEvent,
        delivery::{DeliveryError, DeliveryPolicy},
    };

    let cancel = CancellationToken::new();
    let mut frame = metadata();
    let MediaFrame::Metadata { metadata, .. } = &mut frame else {
        unreachable!()
    };
    // Zero media payload, but the event alone consumes the entire budget.
    metadata.timed_event = Some(TimedStreamEvent {
        scheme_id_uri: "urn:test".into(),
        value: String::new(),
        id: 0,
        duration_ns: None,
        message_data: vec![0; DeliveryPolicy::ordered().limits().max_bytes()].into(),
    });
    let (input, rx) = mpsc::channel(1);
    input.try_send(frame).unwrap();
    drop(input);
    let source = MediaSourceHandle {
        stop: cancel.child_token(),
        rx,
        capabilities: Default::default(),
        task: tokio::spawn(async { Ok(SourceReport::default()) }),
    };
    let (tx, mut output) = mpsc::channel(1);
    let (observed, received) = tokio::sync::oneshot::channel();
    let first = MediaSinkHandle {
        tx: tx.into(),
        kind: SinkKind::Local,
        task: tokio::spawn(async move {
            observed.send(output.recv().await.is_some()).unwrap();
            Ok(SinkCompletion::Complete(SinkReport::default()))
        }),
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("existing.mp4");
    std::fs::write(&path, b"keep").unwrap();
    let recording = spawn_mp4_file_sink(path.clone(), cancel.clone());
    let error = run_fanout_pump(source, vec![first, recording], None, None, cancel)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        ClientError::ClientUtils(ClientUtilsError::Delivery(DeliveryError::FrameTooLarge))
    ));
    assert!(!received.await.unwrap());
    assert_eq!(std::fs::read(&path).unwrap(), b"keep");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[tokio::test(start_paused = true)]
async fn later_sink_failure_while_waiting_for_the_first_permit() {
    let cancel = CancellationToken::new();
    let stop = cancel.child_token();
    let source_stop = stop.clone();
    let (src_tx, src_rx) = mpsc::channel(1);
    src_tx.try_send(metadata()).unwrap();
    let source = MediaSourceHandle {
        stop,
        rx: src_rx,
        capabilities: Default::default(),
        task: tokio::spawn(async move {
            source_stop.cancelled().await;
            Ok(SourceReport::default())
        }),
    };
    let (tx0, rx0) = mpsc::channel(1);
    tx0.try_send(metadata()).unwrap();
    let abort0 = CancellationToken::new();
    let sink_abort = abort0.clone();
    let sink0 = MediaSinkHandle {
        tx: tx0.into(),
        kind: SinkKind::Network {
            abort: abort0.clone(),
        },
        task: tokio::spawn(async move {
            sink_abort.cancelled().await;
            drop(rx0);
            Err(client_utils::errors::ClientUtilsError::Cancelled.into())
        }),
    };
    let (tx1, rx1) = mpsc::channel(1);
    let (fail, go) = tokio::sync::oneshot::channel::<()>();
    let sink1 = MediaSinkHandle {
        tx: tx1.into(),
        kind: SinkKind::Network {
            abort: CancellationToken::new(),
        },
        task: tokio::spawn(async move {
            go.await.unwrap();
            drop(rx1);
            Err(ClientError::InvalidArgument("second sink failed".into()))
        }),
    };
    let pump = run_fanout_pump(source, vec![sink0, sink1], None, None, cancel.clone());
    tokio::pin!(pump);
    assert!(futures::poll!(&mut pump).is_pending());
    assert_eq!(src_tx.capacity(), 1);
    fail.send(()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(20), &mut pump).await;
    assert!(
        abort0.is_cancelled(),
        "a failed output must interrupt a blocked sibling"
    );
    assert!(
        matches!(result,Ok(Err(ClientError::InvalidArgument(msg))) if msg == "second sink failed")
    );
}

#[tokio::test(start_paused = true)]
async fn cleanup_timeout_should_not_hide_first_failure() {
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);
    let cancel = CancellationToken::new();
    let (src_tx, src_rx) = mpsc::channel(1);
    drop(src_tx);
    let source = MediaSourceHandle {
        stop: cancel.child_token(),
        rx: src_rx,
        capabilities: Default::default(),
        task: tokio::spawn(async { Ok(SourceReport::default()) }),
    };
    let (tx0, mut rx0) = mpsc::channel(1);
    let sink0 = MediaSinkHandle {
        tx: tx0.into(),
        kind: SinkKind::Network {
            abort: CancellationToken::new(),
        },
        task: tokio::spawn(async move {
            assert!(rx0.recv().await.is_none());
            std::future::pending().await
        }),
    };
    let (tx1, mut rx1) = mpsc::channel(1);
    let sink1 = MediaSinkHandle {
        tx: tx1.into(),
        kind: SinkKind::Network {
            abort: CancellationToken::new(),
        },
        task: tokio::spawn(async move {
            assert!(rx1.recv().await.is_none());
            Err(ClientError::InvalidArgument("second sink failed".into()))
        }),
    };
    let result = run_fanout_pump(source, vec![sink0, sink1], None, None, cancel).await;
    assert!(matches!(result,Err(ClientError::InvalidArgument(msg)) if msg == "second sink failed"));
    let output = logs.contents();
    assert_eq!(
        output.matches("client.pipeline_cleanup").count(),
        1,
        "{output}"
    );
    assert!(output.contains("client.timeout") && output.contains("output=1"));
    assert!(!output.contains("second sink failed"));
}

#[tokio::test(start_paused = true)]
async fn failed_output_reaps_a_source_stuck_during_shutdown() {
    let cancel = CancellationToken::new();
    let (input, rx) = mpsc::channel(1);
    let source = MediaSourceHandle {
        stop: cancel.child_token(),
        rx,
        capabilities: Default::default(),
        task: tokio::spawn(async move {
            let _input = input;
            std::future::pending().await
        }),
    };
    let source_task = source.task.abort_handle();
    let (tx, rx) = mpsc::channel(1);
    let sink = MediaSinkHandle {
        tx: tx.into(),
        kind: SinkKind::Network {
            abort: CancellationToken::new(),
        },
        task: tokio::spawn(async move {
            drop(rx);
            Err(ClientError::InvalidArgument("publisher refused".into()))
        }),
    };
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        run_fanout_pump(source, vec![sink], None, None, cancel),
    )
    .await
    .expect("source shutdown must be bounded");
    assert!(
        matches!(result, Err(ClientError::InvalidArgument(message)) if message == "publisher refused")
    );
    assert!(source_task.is_finished());
}

#[tokio::test]
async fn setup_stop_distinguishes_a_zero_frame_request_from_an_empty_timed_recording() {
    use crate::{
        cli::FlvOutputMode,
        pipeline::sinks::{flv::spawn_flv_file_sink, mp4::spawn_fmp4_sink},
    };

    let dir = tempfile::tempdir().unwrap();
    let existing_mp4 = dir.path().join("existing.mp4");
    let existing_m4s = dir.path().join("existing.m4s");
    let existing_flv = dir.path().join("existing.flv");
    std::fs::write(&existing_mp4, b"keep-mp4").unwrap();
    std::fs::write(&existing_m4s, b"keep-m4s").unwrap();
    std::fs::write(&existing_flv, b"keep-flv").unwrap();

    // Simulate a source inside `SessionOptions::setup` that returns `Err(Cancelled)` when `source.stop` fires.
    for use_duration in [false, true] {
        let cancel = CancellationToken::new();
        let (_src_tx, src_rx) = mpsc::channel(4);
        let stop = cancel.child_token();
        let stop_wait = stop.clone();
        let source = MediaSourceHandle {
            stop,
            rx: src_rx,
            capabilities: Default::default(),
            task: tokio::spawn(async move {
                stop_wait.cancelled().await;
                Err(rtsp_client::errors::RtspClientError::ClientUtils(
                    client_utils::errors::ClientUtilsError::Cancelled,
                )
                .into())
            }),
        };
        let sinks = vec![
            spawn_stats_sink("stats"),
            spawn_mp4_file_sink(existing_mp4.clone(), cancel.clone()),
            spawn_fmp4_sink(existing_m4s.clone(), cancel.clone()),
            spawn_flv_file_sink(
                existing_flv.clone(),
                FlvOutputMode::Enhanced,
                cancel.clone(),
            ),
        ];
        let (duration, max_frames) = if use_duration {
            (Some(Duration::from_millis(25)), None)
        } else {
            (None, Some(0))
        };
        let result = run_fanout_pump(source, sinks, duration, max_frames, cancel.clone()).await;
        assert!(!cancel.is_cancelled());
        if use_duration {
            assert!(matches!(result, Err(ClientError::EmptyRecording)));
        } else {
            let report = result.expect("the user explicitly requested zero frames");
            assert_eq!(report.frames_forwarded, 0);
            assert_eq!(report.source.kind, "stopped");
        }
        assert_eq!(std::fs::read(&existing_mp4).unwrap(), b"keep-mp4");
        assert_eq!(std::fs::read(&existing_m4s).unwrap(), b"keep-m4s");
        assert_eq!(std::fs::read(&existing_flv).unwrap(), b"keep-flv");
    }

    // Also verify empty outputs stops a setup-phase source cleanly without error.
    let cancel = CancellationToken::new();
    let (_src_tx, src_rx) = mpsc::channel(4);
    let stop = cancel.child_token();
    let stop_wait = stop.clone();
    let source = MediaSourceHandle {
        stop,
        rx: src_rx,
        capabilities: Default::default(),
        task: tokio::spawn(async move {
            stop_wait.cancelled().await;
            Err(client_utils::errors::ClientUtilsError::Cancelled.into())
        }),
    };
    let report = run_fanout_pump(source, Vec::new(), None, None, cancel)
        .await
        .unwrap();
    assert_eq!(report.source.kind, "stopped");
}

#[test]
fn protocol_pull_and_push_reject_invalid_timeouts_upfront() {
    use crate::{
        cli::{
            GlobalOpts, IcePolicyChoice, MoqPublishModeChoice, MoqUnderlayChoice,
            RtspTransportMode, WhepModeChoice,
        },
        pipeline::{
            sinks::protocol::{ProtocolPushConfig, spawn_protocol_push_sink},
            sources::protocol::{ProtocolPullConfig, spawn_protocol_pull_source},
        },
        target::{Direction, PreparedTarget},
    };

    for bad in [Duration::ZERO, Duration::MAX] {
        for ordered in [false, true] {
            let global = GlobalOpts {
                idle_timeout: bad,
                ..GlobalOpts::default()
            };
            let cfg = ProtocolPullConfig {
                target: PreparedTarget::parse(
                    "rtmp://127.0.0.1:1935/live/demo",
                    None,
                    Direction::Pull,
                )
                .unwrap(),
                global,
                rtsp_transport: RtspTransportMode::Tcp,
                whep_mode: WhepModeChoice::ClientOffer,
                ice_policy: IcePolicyChoice::UdpAndTcp,
                ice_servers: Vec::new(),
                layer: None,
                switch_layer_after: Vec::new(),
                auto_layer_after: None,
                request_keyframe_after: None,
                ice_restart_after: None,
                ice_restart_rebind: false,
                moq_underlay: MoqUnderlayChoice::Auto,
                moq: Default::default(),
                ordered,
            };
            let err =
                spawn_protocol_pull_source(cfg, ClientTap::default(), CancellationToken::new())
                    .err()
                    .expect("invalid idle_timeout must fail upfront");
            assert!(matches!(err, ClientError::InvalidArgument(_)), "{err:?}");
        }

        let global = GlobalOpts {
            connect_timeout: bad,
            ..GlobalOpts::default()
        };
        let push_cfg = ProtocolPushConfig {
            target: PreparedTarget::parse("rtsp://127.0.0.1:8554/live/demo", None, Direction::Push)
                .unwrap(),
            global,
            rtsp_transport: RtspTransportMode::Tcp,
            ice_policy: IcePolicyChoice::UdpAndTcp,
            ice_servers: Vec::new(),
            ice_restart_after: None,
            ice_restart_rebind: false,
            simulcast: Vec::new(),
            moq_underlay: MoqUnderlayChoice::Auto,
            moq_publish_mode: MoqPublishModeChoice::Publish,
            source: Default::default(),
        };
        let err =
            spawn_protocol_push_sink(push_cfg, ClientTap::default(), CancellationToken::new())
                .err()
                .expect("invalid connect_timeout must fail upfront");
        assert!(matches!(err, ClientError::InvalidArgument(_)), "{err:?}");
    }
}

#[tokio::test]
async fn command_entrypoints_and_pump_reject_invalid_durations_without_leaking_resources() {
    use crate::{
        cli::{
            FlvOutputMode, GlobalOpts, IcePolicyChoice, MatrixArgs, MatrixEgress, MatrixIngest,
            MoqPublishModeChoice, MoqUnderlayChoice, PaceMode, PipeArgs, PullArgs, PullAssertions,
            PushArgs, PushSourceKind, RtspTransportMode, SyntheticArgs, WhepModeChoice,
        },
        commands::{matrix, pipe, pull, push},
        pipeline::sinks::stats::spawn_stats_sink,
    };

    let dir = tempfile::tempdir().unwrap();
    let tap_path = dir.path().join("tap.jsonl");
    let rec_path = dir.path().join("out.flv");
    let probe_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let probe_addr = probe_listener.local_addr().unwrap();

    for bad in [Duration::ZERO, Duration::MAX] {
        let global_with_tap = GlobalOpts {
            tap_out: Some(tap_path.clone()),
            ..GlobalOpts::default()
        };

        // 1. push::execute rejects bad connect_timeout, idle_timeout, and duration before staging tap or leaking stdin/synthetic workers
        for (g, duration) in [
            (
                GlobalOpts {
                    connect_timeout: bad,
                    ..global_with_tap.clone()
                },
                None,
            ),
            (global_with_tap.clone(), Some(bad)),
        ] {
            let err = push::execute(
                g,
                PushArgs {
                    target: "rtsp://127.0.0.1:8554/live/demo".into(),
                    protocol: None,
                    source: PushSourceKind::Flv,
                    input: Some("-".into()),
                    ivf_pts_as_dts: None,
                    input_rate: None,
                    loop_input: false,
                    pace: PaceMode::Asap,
                    video_track: None,
                    audio_track: None,
                    duration,
                    synthetic: SyntheticArgs::default(),
                    rtsp_transport: RtspTransportMode::Tcp,
                    ice_policy: IcePolicyChoice::UdpAndTcp,
                    ice_servers: Vec::new(),
                    ice_restart_after: None,
                    ice_restart_rebind: false,
                    moq_underlay: MoqUnderlayChoice::Auto,
                    moq_publish_mode: MoqPublishModeChoice::Publish,
                },
            )
            .await
            .unwrap_err();
            assert!(matches!(err, ClientError::InvalidArgument(_)), "{err:?}");
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        }

        // 2. pipe::execute rejects bad timeouts and duration before staging outputs or spawning recording/source tasks
        for (g, duration) in [
            (
                GlobalOpts {
                    idle_timeout: bad,
                    ..global_with_tap.clone()
                },
                None,
            ),
            (global_with_tap.clone(), Some(bad)),
        ] {
            let err = pipe::execute(
                g,
                PipeArgs {
                    input: "-".into(),
                    outputs: vec![
                        rec_path.to_string_lossy().into_owned(),
                        "rtsp://127.0.0.1:8554/live/demo".into(),
                    ],
                    in_format: None,
                    out_format: None,
                    in_protocol: None,
                    out_protocol: None,
                    ivf_pts_as_dts: None,
                    input_rate: None,
                    loop_input: false,
                    pace: PaceMode::Asap,
                    video_track: None,
                    audio_track: None,
                    flv_mode: FlvOutputMode::Enhanced,
                    duration,
                    max_frames: None,
                    synthetic: SyntheticArgs::default(),
                    rtsp_transport: RtspTransportMode::Tcp,
                    whep_mode: WhepModeChoice::ClientOffer,
                    ice_policy: IcePolicyChoice::UdpAndTcp,
                    ice_servers: Vec::new(),
                    moq_underlay: MoqUnderlayChoice::Auto,
                    moq_publish_mode: MoqPublishModeChoice::Publish,
                },
            )
            .await
            .unwrap_err();
            assert!(matches!(err, ClientError::InvalidArgument(_)), "{err:?}");
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        }

        // 3. pull::execute rejects bad overall timeout and duration upfront
        for (duration, timeout) in [(Some(bad), None), (None, Some(bad))] {
            let err = pull::execute(
                global_with_tap.clone(),
                PullArgs {
                    source: "rtmp://127.0.0.1:1935/live/demo".into(),
                    protocol: None,
                    output: Some(rec_path.clone()),
                    out_format: None,
                    flv_mode: FlvOutputMode::Enhanced,
                    discard: false,
                    duration,
                    max_frames: None,
                    timeout,
                    rtsp_transport: RtspTransportMode::Tcp,
                    whep_mode: WhepModeChoice::ClientOffer,
                    ice_policy: IcePolicyChoice::UdpAndTcp,
                    ice_servers: Vec::new(),
                    layer: None,
                    switch_layer_after: Vec::new(),
                    auto_layer_after: None,
                    request_keyframe_after: None,
                    ice_restart_after: None,
                    ice_restart_rebind: false,
                    moq_underlay: MoqUnderlayChoice::Auto,
                    moq: Default::default(),
                    assertions: PullAssertions::default(),
                },
            )
            .await
            .unwrap_err();
            assert!(matches!(err, ClientError::InvalidArgument(_)), "{err:?}");
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        }

        // 4. matrix::execute rejects bad connect_timeout, idle_timeout, and case_duration before contacting --http
        for (g, case_duration) in [
            (
                GlobalOpts {
                    connect_timeout: bad,
                    ..GlobalOpts::default()
                },
                Duration::from_secs(1),
            ),
            (
                GlobalOpts {
                    idle_timeout: bad,
                    ..GlobalOpts::default()
                },
                Duration::from_secs(1),
            ),
            (GlobalOpts::default(), bad),
            (GlobalOpts::default(), Duration::from_secs(1_000_000_000)),
            (GlobalOpts::default(), Duration::from_secs(9_223_372_035)),
        ] {
            let err = matrix::execute(
                g,
                MatrixArgs {
                    http: format!("http://{probe_addr}"),
                    rtmp_port: None,
                    rtsp_port: None,
                    moq_port: None,
                    ingest: vec![MatrixIngest::Rtmp],
                    egress: vec![
                        MatrixEgress::Httpflv,
                        MatrixEgress::Rtsp,
                        MatrixEgress::Hls,
                        MatrixEgress::Dash,
                        MatrixEgress::Whep,
                        MatrixEgress::MoqQuic,
                        MatrixEgress::MoqWt,
                        MatrixEgress::Rtmp,
                        MatrixEgress::Httpfmp4,
                    ],
                    include_advanced: false,
                    stream_prefix: "test".into(),
                    case_duration,
                },
            )
            .await
            .unwrap_err();
            assert!(matches!(err, ClientError::InvalidArgument(_)), "{err:?}");
        }

        // 5. Direct run_fanout_pump aborts and reaps workers cleanly on bad duration
        let cancel = CancellationToken::new();
        let (_src_tx, src_rx) = mpsc::channel(4);
        let stop = cancel.child_token();
        let stop_wait = stop.clone();
        let source = MediaSourceHandle {
            stop,
            rx: src_rx,
            capabilities: Default::default(),
            task: tokio::spawn(async move {
                stop_wait.cancelled().await;
                Err(client_utils::errors::ClientUtilsError::Cancelled.into())
            }),
        };
        let err = run_fanout_pump(
            source,
            vec![spawn_stats_sink("stats")],
            Some(bad),
            None,
            cancel.clone(),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, ClientError::InvalidArgument(_)), "{err:?}");
        assert!(cancel.is_cancelled());
    }

    // Confirm matrix::execute never even opened a TCP connection to probe_listener.
    assert!(
        tokio::time::timeout(Duration::from_millis(10), probe_listener.accept())
            .await
            .is_err()
    );
}

#[test]
fn source_report_bytes_received_distinguishes_unavailable_from_measured_zero() {
    let synthetic = SourceReport {
        kind: "synthetic".into(),
        bytes_received: None,
        ..Default::default()
    };
    let empty_measured = SourceReport {
        kind: "whep".into(),
        bytes_received: Some(0),
        ..Default::default()
    };
    let measured = SourceReport {
        kind: "moq-fetch".into(),
        bytes_received: Some(128),
        ..Default::default()
    };
    assert!(serde_json::to_value(&synthetic).unwrap()["bytes_received"].is_null());
    assert_eq!(
        serde_json::to_value(&empty_measured).unwrap()["bytes_received"],
        serde_json::json!(0)
    );
    assert_eq!(
        serde_json::to_value(&measured).unwrap()["bytes_received"],
        serde_json::json!(128)
    );
}

#[test]
fn webrtc_gap_report_keeps_the_last_sequence_on_each_track() {
    use webrtc_client::engine::{RtpGapSummary, RtpSequenceGap};

    let clean = webrtc_track_detail(&webrtc_client::WebRtcSessionReport::default());
    assert_eq!(clean["rtp_sequence_gaps"], 0);
    assert!(clean.get("webrtc_rtp_gaps").is_none());
    let report = webrtc_client::WebRtcSessionReport {
        rtp_sequence_gaps: 3,
        audio_rtp_gaps: RtpGapSummary {
            events: 1,
            last: Some(RtpSequenceGap {
                expected: u16::MAX,
                received: 1,
            }),
        },
        video_rtp_gaps: RtpGapSummary {
            events: 2,
            last: Some(RtpSequenceGap {
                expected: 512,
                received: 515,
            }),
        },
        ..Default::default()
    };
    let detail = webrtc_track_detail(&report);
    assert_eq!(detail["rtp_sequence_gaps"], 3);
    assert_eq!(
        detail["webrtc_rtp_gaps"],
        serde_json::json!({
            "audio": {"events": 1, "last": {"expected": 65535, "received": 1}},
            "video": {"events": 2, "last": {"expected": 512, "received": 515}}
        })
    );
}

#[test]
fn webrtc_report_does_not_infer_a_pair_from_bytes_or_a_restart() {
    let mut report = webrtc_client::WebRtcSessionReport {
        ice_restarts_started: 2,
        ice_restarts: 1,
        rtp_sequence_gaps: 3,
        bytes_received: 128,
        ..Default::default()
    };
    let missing = webrtc_track_detail(&report);
    assert_eq!(missing["rtp_sequence_gaps"], 3);
    assert!(missing["webrtc_ice"]["selected_pair"].is_null());
    assert_eq!(missing["webrtc_ice"]["restarts_renominated"], 0);
    assert_eq!(missing["webrtc_ice"]["restarts_video_delivered"], 0);
    assert!(missing["webrtc_sync"].is_null());
    report.rtp_sync = Some(client_utils::sink::RtpSync::Fallback {
        reason: client_utils::sink::RtpSyncFallback::Capacity,
    });
    assert_eq!(
        webrtc_track_detail(&report)["webrtc_sync"],
        serde_json::json!({"state":"fallback","reason":"capacity"})
    );
    report.rtp_sync = Some(client_utils::sink::RtpSync::Aligned {
        audio_minus_video_ns: -6_500_000,
    });
    report.fixed_layer.started = 3;
    report.fixed_layer.confirmed = 2;
    report.fixed_layer.video_delivered = 1;
    report.auto_layer.started = 1;
    report.auto_layer.confirmed = 1;
    report.ice_restarts_renominated = 1;
    report.selected_ice_pair = Some(webrtc_client::engine::SelectedIcePair {
        transport: "turn-udp",
        family: "ipv6",
        local_type: "relay",
        remote_type: "host",
        nominated: true,
    });
    let detail = webrtc_track_detail(&report);
    assert_eq!(
        detail["webrtc_sync"],
        serde_json::json!({"state":"aligned","audio_minus_video_ns":-6_500_000})
    );
    assert_eq!(
        detail["webrtc_layers"],
        serde_json::json!({
            "fixed": { "started": 3, "confirmed": 2, "video_delivered": 1 },
            "auto": { "started": 1, "confirmed": 1, "video_delivered": 0 },
        })
    );
    assert_eq!(
        detail["webrtc_ice"],
        serde_json::json!({
            "restarts_started": 2,
            "restarts": 1,
            "restarts_renominated": 1,
            "restarts_video_delivered": 0,
            "selected_pair": {
                "transport": "turn-udp", "family": "ipv6", "local_type": "relay",
                "remote_type": "host", "nominated": true,
            },
        })
    );
}
