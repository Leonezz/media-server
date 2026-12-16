pub mod sinks;
pub mod sources;

use std::time::{Duration, Instant};

use media_core::MediaFrame;
use serde::Serialize;
use tokio::{sync::mpsc, task::JoinHandle};
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};

use crate::{
    errors::{ClientError, ClientResult},
    tap::ClientTap,
};
use sinks::{
    recording::{PreparedRecording, publish_recordings},
    stats::StatsSnapshot,
};

#[derive(Debug, Clone, Default, Serialize)]
pub struct SourceReport {
    pub kind: String,
    pub target: Option<String>,
    pub frames_emitted: u64,
    pub bytes_received: u64,
    pub elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SinkReport {
    pub kind: String,
    pub target: Option<String>,
    pub frames_consumed: u64,
    pub bytes_sent: u64,
    pub elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stats: Option<StatsSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PipelineReport {
    pub source: SourceReport,
    pub sinks: Vec<SinkReport>,
    pub frames_forwarded: u64,
    pub elapsed_ms: u64,
}

pub struct MediaSourceHandle {
    // Duration and frame limits stop workers through child tokens. External cancellation
    // must remain observable until all sinks have finished and files commit.
    stop: CancellationToken,
    pub rx: mpsc::Receiver<MediaFrame>,
    pub task: JoinHandle<ClientResult<SourceReport>>,
    pub keyframe_tx: Option<mpsc::UnboundedSender<Option<String>>>,
}

pub(crate) enum SinkCompletion {
    Complete(SinkReport),
    Prepared(PreparedRecording, SinkReport),
}

pub struct MediaSinkHandle {
    pub tx: mpsc::Sender<MediaFrame>,
    task: JoinHandle<ClientResult<SinkCompletion>>,
    // Local sinks own temporary files. Network sessions have a bounded
    // escalation path after explicit cancellation.
    network: bool,
    pub(crate) recording: bool,
    pub(crate) abort: Option<CancellationToken>,
}

impl MediaSinkHandle {
    async fn finish(mut self, cancel: &CancellationToken) -> ClientResult<SinkCompletion> {
        // EOF is immediate. Only the protocol can distinguish negotiation,
        // a partially written frame and an outstanding acknowledgement.
        drop(self.tx);
        if !self.network {
            return join_result(self.task.await);
        }
        tokio::select! {
            biased;
            result=&mut self.task=> return join_result(result),
            ()=cancel.cancelled()=>{}
        }
        // Leave the cancel bridge time to send Stop and signal hard cancellation.
        match tokio::time::timeout(Duration::from_secs(3), &mut self.task).await {
            Ok(outcome) => join_result(outcome),
            Err(_) => {
                self.task.abort();
                let _ = self.task.await;
                Err(ClientError::Timeout("stopping network output"))
            }
        }
    }
}

fn spawn_cancel_bridge<C: Send + 'static>(
    cancel: CancellationToken,
    hard_cancel: CancellationToken,
    tx: mpsc::Sender<C>,
    stop_cmd: C,
) -> AbortOnDropHandle<()> {
    AbortOnDropHandle::new(tokio::spawn(async move {
        cancel.cancelled().await;
        // A full control channel must not prevent escalation.
        let _ = tx.try_send(stop_cmd);
        tokio::time::sleep(Duration::from_secs(2)).await;
        hard_cancel.cancel();
    }))
}

fn join_result<T>(res: Result<ClientResult<T>, tokio::task::JoinError>) -> ClientResult<T> {
    res.map_err(|e| ClientError::Encoder(format!("pipeline task failed: {e}")))?
}

async fn finish_sinks(
    completed: Vec<SinkCompletion>,
    has_recording: bool,
    cancel: CancellationToken,
    tap: ClientTap,
) -> ClientResult<Vec<SinkReport>> {
    let mut files = Vec::new();
    let reports = completed
        .into_iter()
        .map(|output| match output {
            SinkCompletion::Complete(report) => report,
            SinkCompletion::Prepared(file, report) => {
                files.push(file);
                report
            }
        })
        .collect();
    if !files.is_empty() || matches!(tap, ClientTap::Jsonl(_)) {
        join_result(
            tokio::task::spawn_blocking(move || {
                files.extend(tap.finish()?);
                publish_recordings(files, &cancel)
            })
            .await,
        )?;
    } else if has_recording && cancel.is_cancelled() {
        return Err(client_utils::errors::ClientUtilsError::Cancelled.into());
    }
    Ok(reports)
}

pub async fn run_fanout_pump(
    source: MediaSourceHandle,
    sinks: Vec<MediaSinkHandle>,
    duration: Option<Duration>,
    max_frames: Option<u64>,
    cancel: CancellationToken,
) -> ClientResult<PipelineReport> {
    run_with_tap(
        source,
        sinks,
        duration,
        max_frames,
        cancel,
        ClientTap::default(),
    )
    .await
}

async fn any_sink_closed(sinks: &[MediaSinkHandle]) {
    if sinks.is_empty() {
        return std::future::pending().await;
    }
    futures::future::select_all(sinks.iter().map(|s| Box::pin(s.tx.closed()))).await;
}

async fn join_optional_source(
    task: &mut Option<JoinHandle<ClientResult<SourceReport>>>,
) -> ClientResult<SourceReport> {
    match task.as_mut() {
        Some(handle) => {
            let res = join_result(handle.await);
            *task = None;
            res
        }
        None => std::future::pending().await,
    }
}

fn trigger_pipeline_abort(
    induced_cancel: &mut bool,
    source_stop: &CancellationToken,
    cancel: &CancellationToken,
    abort_tokens: &[CancellationToken],
) {
    source_stop.cancel();
    if !cancel.is_cancelled() {
        *induced_cancel = true;
        cancel.cancel();
    }
    for tok in abort_tokens {
        tok.cancel();
    }
}

pub(crate) async fn run_with_tap(
    mut source: MediaSourceHandle,
    sinks: Vec<MediaSinkHandle>,
    duration: Option<Duration>,
    max_frames: Option<u64>,
    cancel: CancellationToken,
    tap: ClientTap,
) -> ClientResult<PipelineReport> {
    let started = Instant::now();
    let has_recording = sinks.iter().any(|s| s.recording);
    let abort_tokens: Vec<CancellationToken> =
        sinks.iter().filter_map(|s| s.abort.clone()).collect();
    let mut source_task = Some(source.task);
    let mut source_outcome: Option<ClientResult<SourceReport>> = None;
    let mut induced_cancel = false;

    let deadline = duration.and_then(|d| tokio::time::Instant::now().checked_add(d));
    let limit = async {
        match deadline {
            Some(dl) => tokio::time::sleep_until(dl).await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(limit);
    let mut frames_forwarded = 0;
    let mut reached_limit = false;
    let mut unexpected_close = false;
    let mut permits = Vec::with_capacity(sinks.len());
    'forward: while !sinks.is_empty() {
        if max_frames.is_some_and(|max| frames_forwarded >= max) {
            reached_limit = true;
            break;
        }
        let frame = tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            _ = &mut limit => {
                reached_limit = true;
                break;
            }
            src_res = join_optional_source(&mut source_task), if source_task.is_some() => match src_res {
                Ok(report) => {
                    source_outcome = Some(Ok(report));
                    continue 'forward;
                }
                Err(err) => {
                    let is_ext_cancel = cancel.is_cancelled() && !induced_cancel && err.is_cancelled();
                    source_outcome = Some(Err(err));
                    if !is_ext_cancel {
                        trigger_pipeline_abort(&mut induced_cancel, &source.stop, &cancel, &abort_tokens);
                    }
                    break 'forward;
                }
            },
            _ = any_sink_closed(&sinks) => {
                unexpected_close = !cancel.is_cancelled();
                if unexpected_close {
                    trigger_pipeline_abort(&mut induced_cancel, &source.stop, &cancel, &abort_tokens);
                }
                break 'forward;
            }
            frame = source.rx.recv() => match frame {
                Some(frame) => frame,
                None => break,
            }
        };
        let media = matches!(frame, MediaFrame::Video { .. } | MediaFrame::Audio { .. });
        // Reserve before delivery so a deadline cannot split one frame across outputs.
        for sink in &sinks {
            let permit = loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break 'forward,
                    _ = &mut limit => {
                        reached_limit = true;
                        break 'forward;
                    }
                    src_res = join_optional_source(&mut source_task), if source_task.is_some() => match src_res {
                        Ok(report) => {
                            source_outcome = Some(Ok(report));
                        }
                        Err(err) => {
                            let is_ext_cancel = cancel.is_cancelled() && !induced_cancel && err.is_cancelled();
                            source_outcome = Some(Err(err));
                            if !is_ext_cancel {
                                trigger_pipeline_abort(&mut induced_cancel, &source.stop, &cancel, &abort_tokens);
                            }
                            break 'forward;
                        }
                    },
                    permit = sink.tx.reserve() => break permit,
                }
            };
            let Ok(permit) = permit else {
                // The protocol can handle Stop and drop its receiver between
                // polling cancellation and reserve(). Still join it for errors.
                unexpected_close = !cancel.is_cancelled();
                if unexpected_close {
                    trigger_pipeline_abort(
                        &mut induced_cancel,
                        &source.stop,
                        &cancel,
                        &abort_tokens,
                    );
                }
                break 'forward;
            };
            permits.push(permit);
        }
        if let Some(last) = permits.pop() {
            for permit in permits.drain(..) {
                permit.send(frame.clone());
            }
            last.send(frame);
        }
        frames_forwarded += u64::from(media);
    }
    drop(permits);
    let natural_source_eof =
        !reached_limit && !unexpected_close && !cancel.is_cancelled() && !sinks.is_empty();
    if reached_limit || unexpected_close || sinks.is_empty() {
        source.stop.cancel();
    }
    source.rx.close();

    if natural_source_eof && source_outcome.is_none() && source_task.is_some() {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {}
            src_res = join_optional_source(&mut source_task) => {
                if let Err(ref err) = src_res {
                    let is_ext_cancel = cancel.is_cancelled() && !induced_cancel && err.is_cancelled();
                    if !is_ext_cancel {
                        trigger_pipeline_abort(&mut induced_cancel, &source.stop, &cancel, &abort_tokens);
                    }
                }
                source_outcome = Some(src_res);
            }
            _ = any_sink_closed(&sinks) => {
                unexpected_close = !cancel.is_cancelled();
                if unexpected_close {
                    trigger_pipeline_abort(&mut induced_cancel, &source.stop, &cancel, &abort_tokens);
                }
            }
        }
    }

    // Join everything even on error. Dropping a prepared output only removes its own temporary file.
    let sink_count = sinks.len();
    let mut sink_outcomes: Vec<Option<ClientResult<SinkCompletion>>> =
        (0..sink_count).map(|_| None).collect();
    let mut sink_futs: futures::stream::FuturesUnordered<_> = sinks
        .into_iter()
        .enumerate()
        .map(|(idx, sink)| {
            let c = cancel.clone();
            async move { (idx, sink.finish(&c).await) }
        })
        .collect();

    while source_task.is_some() || !sink_futs.is_empty() {
        tokio::select! {
            src_res = join_optional_source(&mut source_task), if source_task.is_some() => {
                if let Err(ref err) = src_res {
                    let is_ext_cancel = cancel.is_cancelled() && !induced_cancel && err.is_cancelled();
                    if !is_ext_cancel {
                        trigger_pipeline_abort(&mut induced_cancel, &source.stop, &cancel, &abort_tokens);
                    }
                }
                source_outcome = Some(src_res);
            }
            maybe_sink = futures::StreamExt::next(&mut sink_futs), if !sink_futs.is_empty() => {
                if let Some((idx, res)) = maybe_sink {
                    if let Err(ref err) = res {
                        let is_ext_cancel = cancel.is_cancelled() && !induced_cancel && err.is_cancelled();
                        if !is_ext_cancel {
                            trigger_pipeline_abort(&mut induced_cancel, &source.stop, &cancel, &abort_tokens);
                        }
                    }
                    sink_outcomes[idx] = Some(res);
                }
            }
        }
    }

    let source_res = source_outcome.expect("source task joined");
    let sink_results: Vec<ClientResult<SinkCompletion>> = sink_outcomes
        .into_iter()
        .map(|slot| slot.expect("sink task joined"))
        .collect();

    let mut first_cancelled_err: Option<ClientError> = None;
    let source = match source_res {
        Ok(rep) => Some(rep),
        Err(err) if !err.is_cancelled() => return Err(err),
        Err(err) => {
            first_cancelled_err = Some(err);
            None
        }
    };
    let mut completed = Vec::with_capacity(sink_results.len());
    for res in sink_results {
        match res {
            Ok(comp) => completed.push(comp),
            Err(err) if !err.is_cancelled() => return Err(err),
            Err(err) => {
                if first_cancelled_err.is_none() {
                    first_cancelled_err = Some(err);
                }
            }
        }
    }
    if unexpected_close {
        return Err(ClientError::Encoder("sink closed during delivery".into()));
    }
    if let Some(err) = first_cancelled_err {
        return Err(err);
    }
    let source = source.expect("source report available");
    let sinks = finish_sinks(completed, has_recording, cancel, tap).await?;
    Ok(PipelineReport {
        source,
        sinks,
        frames_forwarded,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        cli::SyntheticArgs,
        pipeline::{
            sinks::{mp4::spawn_mp4_file_sink, stats::spawn_stats_sink},
            sources::synthetic::spawn_synthetic_source,
        },
    };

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
            tx,
            network: true,
            recording: false,
            abort: None,
            task: tokio::spawn(async move {
                hard_cancel.cancelled().await;
                Err(client_utils::errors::ClientUtilsError::Cancelled.into())
            }),
        };
        cancel.cancel();
        let result = tokio::time::timeout(Duration::from_secs(3), sink.finish(&cancel))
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
            tx,
            network: true,
            recording: false,
            abort: None,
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
        sink.finish(&cancel).await.unwrap();
        assert!(!cancel.is_cancelled());
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_aborts_and_reaps_an_unresponsive_protocol() {
        let cancel = CancellationToken::new();
        let (tx, rx) = mpsc::channel(1);
        let observer = tx.clone();
        let sink = MediaSinkHandle {
            tx,
            network: true,
            recording: false,
            abort: None,
            task: tokio::spawn(async move {
                let _rx = rx;
                std::future::pending().await
            }),
        };
        cancel.cancel();
        assert!(matches!(
            sink.finish(&cancel).await,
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
            keyframe_tx: None,
            task: tokio::spawn(async { Ok(SourceReport::default()) }),
        };
        let (tx, mut rx) = mpsc::channel(1);
        let sink = MediaSinkHandle {
            tx,
            network: true,
            recording: false,
            abort: None,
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
            keyframe_tx: None,
            task: tokio::spawn(async { Ok(SourceReport::default()) }),
        };
        let (tx, output) = mpsc::channel(1);
        tx.try_send(frame).unwrap();
        let sink = MediaSinkHandle {
            tx,
            network: true,
            recording: false,
            abort: None,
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
            Err(ClientError::Encoder(message)) if message == "sink closed during delivery"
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
        let mut source =
            spawn_synthetic_source(SyntheticArgs::default(), input_stop.clone()).unwrap();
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
            keyframe_tx: None,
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
        let result =
            run_fanout_pump(source, vec![recording, sibling], None, max_frames, cancel).await;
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
            keyframe_tx: None,
            task: tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(10)).await;
                Err(ClientError::Discovery("upstream pull broke".into()))
            }),
        };

        let sent_graceful_eof = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let eof_flag = sent_graceful_eof.clone();
        let hard_abort = CancellationToken::new();
        let sink_abort = hard_abort.clone();
        let (sink_tx, mut sink_rx) = mpsc::channel(4);
        let push_sink = MediaSinkHandle {
            tx: sink_tx,
            network: true,
            recording: false,
            abort: Some(hard_abort),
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
            matches!(err, ClientError::Discovery(ref msg) if msg == "upstream pull broke"),
            "expected primary source error, got {err:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn sink_failure_aborts_earlier_indexed_sibling_and_preserves_non_cancelled_error() {
        for failing_sink_returns_err in [true, false] {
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
            let mut held_src_tx = (!failing_sink_returns_err).then_some(src_tx);
            let stop = cancel.child_token();
            let stop_wait = stop.clone();
            let source = MediaSourceHandle {
                stop,
                rx: src_rx,
                keyframe_tx: None,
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
                tx: tx0,
                network: true,
                recording: false,
                abort: Some(hard_abort),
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

            // Sink 1 (index 1): fails during drain (or closes rx unexpectedly with Ok)
            let (tx1, mut rx1) = mpsc::channel(4);
            let sink1 = MediaSinkHandle {
                tx: tx1,
                network: true,
                recording: false,
                abort: None,
                task: tokio::spawn(async move {
                    let _ = rx1.recv().await;
                    drop(rx1);
                    if failing_sink_returns_err {
                        tokio::time::sleep(Duration::from_millis(20)).await;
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
                    matches!(err, ClientError::Encoder(ref m) if m == "sink closed during delivery"),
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
            keyframe_tx: None,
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
}
