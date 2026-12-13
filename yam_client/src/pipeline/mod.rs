pub mod sinks;
pub mod sources;

use std::time::{Duration, Instant};

use media_core::MediaFrame;
use serde::Serialize;
use tokio::{sync::mpsc, task::JoinHandle};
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

pub struct MediaSinkHandle {
    pub tx: mpsc::Sender<MediaFrame>,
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
    let deadline = duration.map(|d| tokio::time::Instant::now() + d);
    let mut frames_forwarded = 0u64;

    loop {
        if let Some(limit) = max_frames
            && frames_forwarded >= limit
        {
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
            _ = cancel.cancelled() => break,
            _ = sleep_deadline => {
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
        for (idx, sink) in sinks.into_iter().enumerate() {
            let to_send = if idx == last_idx {
                opt_frame.take().unwrap()
            } else {
                opt_frame.as_ref().unwrap().clone()
            };
            if sink.tx.send(to_send).await.is_ok() {
                active_sinks.push(sink);
            } else {
                // Keep finished sink handle? Wait on it at the end by draining failed sinks too.
                active_sinks.push(sink);
                cancel.cancel();
                break;
            }
        }
        sinks = active_sinks;
        if is_media_frame {
            frames_forwarded += 1;
        }
    }

    // Signal EOF to all sinks by dropping senders, and close source receiver.
    source.rx.close();
    let mut sink_tasks = Vec::with_capacity(sinks.len());
    for sink in sinks {
        drop(sink.tx);
        sink_tasks.push(sink.task);
    }

    let source_res = source
        .task
        .await
        .map_err(|e| crate::errors::ClientError::Encoder(format!("source task panicked: {e}")))?;
    let mut sink_reports = Vec::with_capacity(sink_tasks.len());
    for task in sink_tasks {
        let rep = task.await.map_err(|e| {
            crate::errors::ClientError::Encoder(format!("sink task panicked: {e}"))
        })??;
        sink_reports.push(rep);
    }
    let source_report = source_res?;

    Ok(PipelineReport {
        source: source_report,
        sinks: sink_reports,
        frames_forwarded,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}
