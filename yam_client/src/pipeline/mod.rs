pub mod sinks;
pub mod sources;

use std::time::{Duration, Instant};

use media_core::MediaFrame;
use serde::Serialize;
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

use crate::{errors::ClientResult, pipeline::sinks::stats::StatsSnapshot};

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
    pub rx: mpsc::Receiver<MediaFrame>,
    pub task: JoinHandle<ClientResult<SourceReport>>,
    pub keyframe_tx: Option<mpsc::UnboundedSender<Option<String>>>,
}

/// Two-phase publication decision delivered by [`run_fanout_pump`] to file sinks after upstream
/// and all sibling sink outcomes have been verified. File sinks default to aborting (deleting
/// temporary files and preserving any pre-existing target file) unless [`Self::Publish`] is
/// explicitly received.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SinkCommit {
    Publish,
    Abort,
}

/// Two-phase commit channels for transactional file sinks:
/// 1. The sink finalizes and `sync_all`s its temporary `.yams-tmp-*` file and sends `true` on
///    `prepared_tx` (or `false` / drops on error) without touching the destination path.
/// 2. [`run_fanout_pump`] awaits `source`, all non-transactional sinks (e.g. HTTP/CMAF/RTMP push),
///    and all `prepared_rx` votes before sending [`SinkCommit::Publish`] or [`SinkCommit::Abort`].
pub struct SinkTwoPhase {
    pub prepared_rx: oneshot::Receiver<bool>,
    pub commit_tx: oneshot::Sender<SinkCommit>,
}

pub struct MediaSinkHandle {
    pub tx: mpsc::Sender<MediaFrame>,
    pub two_phase: Option<SinkTwoPhase>,
    pub task: JoinHandle<ClientResult<SinkReport>>,
}

pub async fn run_fanout_pump(
    mut source: MediaSourceHandle,
    mut sinks: Vec<MediaSinkHandle>,
    duration: Option<Duration>,
    max_frames: Option<u64>,
    cancel: CancellationToken,
) -> ClientResult<PipelineReport> {
    let started = Instant::now();
    let deadline = duration.and_then(|d| tokio::time::Instant::now().checked_add(d));
    let mut frames_forwarded = 0u64;
    let mut reached_stop_point = false;
    let mut interrupted_by_external_cancel = false;
    let mut aborted_by_sink_error = false;

    loop {
        if let Some(limit) = max_frames
            && frames_forwarded >= limit
        {
            reached_stop_point = true;
            cancel.cancel();
            break;
        }
        if sinks.is_empty() {
            cancel.cancel();
            break;
        }

        let sleep_deadline = async {
            match deadline {
                Some(dl) => tokio::time::sleep_until(dl).await,
                None => std::future::pending::<()>().await,
            }
        };

        let frame = tokio::select! {
            _ = cancel.cancelled() => {
                interrupted_by_external_cancel = true;
                break;
            }
            _ = sleep_deadline => {
                reached_stop_point = true;
                cancel.cancel();
                break;
            }
            maybe = source.rx.recv() => match maybe {
                Some(frame) => frame,
                None => break,
            }
        };

        let is_media_frame = matches!(frame, MediaFrame::Video { .. } | MediaFrame::Audio { .. });
        let mut active_sinks = Vec::with_capacity(sinks.len());
        let last_idx = sinks.len().saturating_sub(1);
        let mut opt_frame = Some(frame);
        let mut iter = sinks.into_iter().enumerate();
        while let Some((idx, sink)) = iter.next() {
            let to_send = if idx == last_idx {
                opt_frame.take().unwrap()
            } else {
                opt_frame.as_ref().unwrap().clone()
            };
            if sink.tx.send(to_send).await.is_ok() {
                active_sinks.push(sink);
            } else {
                aborted_by_sink_error = true;
                active_sinks.push(sink);
                for (_, remaining) in iter {
                    active_sinks.push(remaining);
                }
                cancel.cancel();
                break;
            }
        }
        sinks = active_sinks;
        if aborted_by_sink_error {
            break;
        }
        if is_media_frame {
            frames_forwarded += 1;
        }
    }

    // 1. Signal frame-stream EOF to all sinks and close source receiver so both sides finish
    //    draining in-flight media frames without blocking on channel backpressure.
    source.rx.close();
    let total_sinks = sinks.len();
    let mut non_tx_tasks = Vec::new();
    let mut tx_sinks = Vec::new();
    for (idx, sink) in sinks.into_iter().enumerate() {
        drop(sink.tx);
        match sink.two_phase {
            Some(tp) => tx_sinks.push((idx, tp, sink.task)),
            None => non_tx_tasks.push((idx, sink.task)),
        }
    }

    // 2. Phase 1: await upstream source completion, all non-transactional sinks (e.g. CMAF/RTMP/WHIP
    //    network uploads whose final status may fail after all frames were queued), and every
    //    transactional file sink's temporary-file `prepare` vote BEFORE replacing any target file.
    let source_res = source
        .task
        .await
        .map_err(|e| crate::errors::ClientError::Encoder(format!("source task panicked: {e}")))?;

    let mut ordered_results: Vec<Option<ClientResult<SinkReport>>> =
        (0..total_sinks).map(|_| None).collect();
    let mut any_sink_failed = false;

    for (idx, task) in non_tx_tasks {
        let res = match task.await {
            Ok(inner) => inner,
            Err(e) => Err(crate::errors::ClientError::Encoder(format!(
                "sink task panicked: {e}"
            ))),
        };
        if res.is_err() {
            any_sink_failed = true;
        }
        ordered_results[idx] = Some(res);
    }

    let mut pending_commits = Vec::with_capacity(tx_sinks.len());
    for (idx, tp, task) in tx_sinks {
        let prepared_ok = matches!(tp.prepared_rx.await, Ok(true));
        if !prepared_ok {
            any_sink_failed = true;
        }
        pending_commits.push((idx, tp.commit_tx, task));
    }

    // 3. Phase 2: broadcast atomic Publish vs Abort decision to all prepared file sinks, then
    //    await every file sink task so temporary files are guaranteed renamed or removed.
    let allow_publish = source_res.is_ok()
        && !aborted_by_sink_error
        && !any_sink_failed
        && (!interrupted_by_external_cancel || reached_stop_point);
    let decision = if allow_publish {
        SinkCommit::Publish
    } else {
        SinkCommit::Abort
    };
    for (_, commit_tx, _) in &mut pending_commits {
        // Move out via Option isn't needed if we consume pending_commits in two passes or split vecs
        let _ = commit_tx;
    }
    let mut file_tasks = Vec::with_capacity(pending_commits.len());
    for (idx, commit_tx, task) in pending_commits {
        let _ = commit_tx.send(decision);
        file_tasks.push((idx, task));
    }

    for (idx, task) in file_tasks {
        let res = match task.await {
            Ok(inner) => inner,
            Err(e) => Err(crate::errors::ClientError::Encoder(format!(
                "sink task panicked: {e}"
            ))),
        };
        ordered_results[idx] = Some(res);
    }

    let mut sink_reports = Vec::with_capacity(total_sinks);
    let mut first_sink_err = None;
    for slot in ordered_results {
        match slot.expect("every sink slot populated") {
            Ok(rep) => sink_reports.push(rep),
            Err(err) => {
                if first_sink_err.is_none() {
                    first_sink_err = Some(err);
                }
            }
        }
    }

    let source_report = source_res?;
    if let Some(err) = first_sink_err {
        return Err(err);
    }

    Ok(PipelineReport {
        source: source_report,
        sinks: sink_reports,
        frames_forwarded,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}
