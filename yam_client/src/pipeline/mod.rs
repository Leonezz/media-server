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

pub(crate) async fn run_with_tap(
    mut source: MediaSourceHandle,
    sinks: Vec<MediaSinkHandle>,
    duration: Option<Duration>,
    max_frames: Option<u64>,
    cancel: CancellationToken,
    tap: ClientTap,
) -> ClientResult<PipelineReport> {
    let started = Instant::now();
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
            frame = source.rx.recv() => match frame {
                Some(frame) => frame,
                None => break,
            }
        };
        let media = matches!(frame, MediaFrame::Video { .. } | MediaFrame::Audio { .. });
        // Reserve before delivery so a deadline cannot split one frame across outputs.
        for sink in &sinks {
            let permit = tokio::select! {
                biased;
                _ = cancel.cancelled() => break 'forward,
                _ = &mut limit => {
                    reached_limit = true;
                    break 'forward;
                }
                permit = sink.tx.reserve() => permit,
            };
            let Ok(permit) = permit else {
                // The protocol can handle Stop and drop its receiver between
                // polling cancellation and reserve(). Still join it for errors.
                unexpected_close = !cancel.is_cancelled();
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
    if reached_limit || unexpected_close || sinks.is_empty() {
        source.stop.cancel();
    }
    if unexpected_close {
        cancel.cancel();
    }
    source.rx.close();
    let tasks = sinks.into_iter().map(|sink| sink.finish(&cancel));
    // Join everything even on error. Dropping a prepared output only removes its own temporary file.
    let (source_result, results) = tokio::join!(source.task, futures::future::join_all(tasks));
    let source = join_result(source_result)?;
    let completed = results.into_iter().collect::<ClientResult<Vec<_>>>()?;
    if unexpected_close {
        return Err(ClientError::Encoder("sink closed during delivery".into()));
    }
    let sinks = finish_sinks(completed, cancel, tap).await?;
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
}
