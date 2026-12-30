mod driver;
mod output;
pub(crate) use driver::run_with_tap;
pub use output::MediaSinkSender;

pub mod sinks;
pub mod sources;

use std::time::Duration;

use media_core::MediaFrame;
use serde::Serialize;
use tokio::{sync::mpsc, task::JoinHandle};
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};
use yams_diagnostics::{log_failure, log_task_exit};

use crate::{
    errors::{ClientError, ClientResult},
    tap::TapRecording,
};

pub(crate) fn validate_timeout(name: &str, duration: Duration) -> ClientResult<()> {
    media_core::delivery::validate_duration(duration).map_err(|_| {
        ClientError::InvalidArgument(format!(
            "{name} must be positive and within representable clock range"
        ))
    })
}

use sinks::{
    recording::{PreparedRecording, publish_recordings},
    stats::StatsSnapshot,
};

fn webrtc_track_detail(report: &webrtc_client::WebRtcSessionReport) -> serde_json::Value {
    use client_utils::sink::RtpSync;
    let sync = report.rtp_sync.map(|sync| match sync {
        RtpSync::Waiting => serde_json::json!({ "state": "waiting" }),
        RtpSync::Aligned {
            audio_minus_video_ns,
        } => serde_json::json!({
            "state": "aligned", "audio_minus_video_ns": audio_minus_video_ns,
        }),
        RtpSync::Fallback { reason } => serde_json::json!({
            "state": "fallback", "reason": reason.as_str(),
        }),
    });
    let layer = |progress: webrtc_client::client::WhepLayerProgress| {
        serde_json::json!({
            "started": progress.started,
            "confirmed": progress.confirmed,
            "video_delivered": progress.video_delivered,
        })
    };
    let mut detail = serde_json::json!({
        "webrtc_sync": sync,
        "rtp_sequence_gaps": report.rtp_sequence_gaps,
        "webrtc_layers": {
            "fixed": layer(report.fixed_layer),
            "auto": layer(report.auto_layer),
        },
        "webrtc_ice": {
            "restarts_started": report.ice_restarts_started,
            "restarts": report.ice_restarts,
            "restarts_renominated": report.ice_restarts_renominated,
            "restarts_video_delivered": report.ice_restarts_video_delivered,
            "selected_pair": report.selected_ice_pair.map(|p| serde_json::json!({
                "transport": p.transport,
                "family": p.family,
                "local_type": p.local_type,
                "remote_type": p.remote_type,
                "nominated": p.nominated,
            })),
        },
        "webrtc_tracks": {
            "offered": report.offered,
            "selected": report.selected(),
            "codecs": {
                "video": report.video_codec.map(|c| c.as_sdp_name()),
                "audio": report.audio_codec.map(|c| c.as_sdp_name()),
            },
            "received": report.received,
            "packetized": report.packetized,
            "omitted": report.omitted(),
        }
    });
    if report.rtp_sequence_gaps != 0 {
        let track = |gaps: webrtc_client::engine::RtpGapSummary| {
            serde_json::json!({
                "events": gaps.events,
                "last": gaps.last.map(|gap| serde_json::json!({
                    "expected": gap.expected,
                    "received": gap.received,
                })),
            })
        };
        detail["webrtc_rtp_gaps"] = serde_json::json!({
            "audio": track(report.audio_rtp_gaps),
            "video": track(report.video_rtp_gaps),
        });
    }
    detail
}

/// Keep setup distinct from delivery. The latter includes initialization
/// records and only the downstream statistics identify actual media samples.
fn moq_detail(report: &moq_client::MoqSessionReport) -> serde_json::Value {
    use moq_client::engine::MoqSetupProgress;
    let progress = match report.setup_progress {
        MoqSetupProgress::BeforeSession => "before_session",
        MoqSetupProgress::Connecting => "connecting",
        MoqSetupProgress::QuicConnected => "quic_connected",
        MoqSetupProgress::TransportReady => "transport_ready",
        MoqSetupProgress::SetupComplete => "setup_complete",
        MoqSetupProgress::CatalogReceived => "catalog_received",
        MoqSetupProgress::Subscribed => "subscribed",
        MoqSetupProgress::PublishReady => "publish_ready",
        MoqSetupProgress::FetchReady => "fetch_ready",
    };
    let first_late_object = report.first_late_object.map(|late| {
        serde_json::json!({
            "track": late.track.map_or("unknown", |kind| kind.track_name()),
            "alias": late.alias.0,
            "group": late.location.group.0,
            "subgroup": late.subgroup.map(|id| id.0),
            "object": late.location.object.0,
            "newer_group": late.newer_group.0,
        })
    });
    serde_json::json!({
        "moq": {
            "setup_progress": progress,
            "late_objects": report.late_objects,
            "first_late_object": first_late_object,
            "bytes_sent": report.bytes_sent,
            "bytes_received": report.bytes_received,
            "frames_delivered": report.frames_delivered,
            "frames_published": report.frames_published,
        }
    })
}

/// Measured summary emitted by the input source driver.
///
/// Completion boundaries belong to the owning source driver rather than pipeline fan-out totals:
/// - `frames_emitted`: frames produced by the source driver (protocol pull drivers such as WHEP
///   and MoQ count frames flushed to the source `FrameSink`, including synthesized
///   `VideoConfig` / `AudioConfig` / `Metadata`; demux/file sources count emitted frames).
/// - `bytes_received`: measured wire/file input bytes (`Some(n)`), or `None` (JSON `null` / text
///   `n/a`) when no byte stream exists (e.g. `synthetic`, or a source stopped before setup
///   measurement). For WHEP this measures UDP and RFC 4571 ICE-TCP socket bytes (excluding HTTP
///   signaling); for MoQ this measures QUIC/UDP wire datagrams across Raw QUIC and WebTransport.
#[derive(Debug, Clone, Default, Serialize)]
pub struct SourceReport {
    pub kind: String,
    pub target: Option<String>,
    pub frames_emitted: u64,
    /// Measured input wire/file bytes, or `None` when the source has no byte stream (e.g. `synthetic`).
    pub bytes_received: Option<u64>,
    pub elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<serde_json::Value>,
}

/// Measured summary emitted by each output sink driver.
///
/// - `frames_consumed`: frames accepted by the sink's own completion boundary (for WHIP, CMAF,
///   RTSP, MoQ, and `stats`/`discard`, negotiated `Video` and `Audio` frames accepted/published,
///   excluding unsent pre-accept or rejected frames; for FLV/MP4/RTMP muxers, muxed tags/samples).
/// - `bytes_sent`: measured outbound wire or file bytes written by the sink (for WHIP, UDP and
///   RFC 4571 ICE-TCP socket bytes excluding HTTP signaling and dropped packets; for MoQ,
///   QUIC/UDP wire datagram bytes including `CONNECTION_CLOSE`; for `stats`/`discard`, observed
///   `Video`/`Audio` payload bytes).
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

/// End-to-end summary of a `pull`, `push`, or `pipe` pipeline execution.
///
/// `frames_forwarded` counts `MediaFrame::Video` and `MediaFrame::Audio` samples committed by the
/// pipeline supervisor to all sink channels (excluding `Metadata`, `VideoConfig`, and
/// `AudioConfig`), which can differ from source/sink driver counts when configuration frames are
/// emitted or when cancellation/Stop interrupts buffered sink queues.
#[derive(Debug, Clone, Serialize)]
pub struct PipelineReport {
    pub source: SourceReport,
    pub sinks: Vec<SinkReport>,
    pub frames_forwarded: u64,
    pub elapsed_ms: u64,
}

/// Facts available to all push sinks before the first frame is delivered.
#[derive(Clone, Default)]
pub struct SourceCapabilities {
    pub keyframe_tx: Option<mpsc::Sender<Option<String>>>,
    pub(crate) single_track: Option<SingleTrack>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SingleTrack {
    Audio,
    Video,
}

pub struct MediaSourceHandle {
    // Duration and frame limits stop workers through child tokens. External cancellation
    // must remain observable until all sinks have finished and files commit.
    stop: CancellationToken,
    pub rx: mpsc::Receiver<MediaFrame>,
    pub task: JoinHandle<ClientResult<SourceReport>>,
    pub capabilities: SourceCapabilities,
}

pub(crate) enum SinkCompletion {
    Complete(SinkReport),
    Prepared(PreparedRecording, SinkReport),
}

enum SinkKind {
    Local,
    Streamed { stop: CancellationToken },
    Recording { stop: CancellationToken },
    Network { abort: CancellationToken },
}

pub struct MediaSinkHandle {
    pub tx: MediaSinkSender,
    task: JoinHandle<ClientResult<SinkCompletion>>,
    kind: SinkKind,
}

impl MediaSinkHandle {
    // The supervisor keeps the sole sender until it has decided how to
    // terminate delivery. Monitoring the task must not signal EOF.
    fn split(
        self,
        cancel: &CancellationToken,
    ) -> (
        MediaSinkSender,
        impl Future<Output = ClientResult<SinkCompletion>>,
    ) {
        let join = async move {
            match self.kind {
                SinkKind::Network { .. } => {
                    join_stoppable(self.task, cancel, "stopping network output").await
                }
                SinkKind::Local | SinkKind::Streamed { .. } | SinkKind::Recording { .. } => {
                    join_result(self.task.await)
                }
            }
        };
        (self.tx, join)
    }
}

async fn join_stoppable<T>(
    mut task: JoinHandle<ClientResult<T>>,
    stop: &CancellationToken,
    phase: &'static str,
) -> ClientResult<T> {
    tokio::select! {
        biased;
        result = &mut task => return join_result(result),
        () = stop.cancelled() => {}
    }
    // Leave the bridge time to send Stop and escalate to hard cancellation.
    // Natural EOF is governed by the protocol's own progress deadlines.
    match tokio::time::timeout(Duration::from_secs(3), &mut task).await {
        Ok(result) => join_result(result),
        Err(_) => {
            task.abort();
            match task.await {
                Err(join) if !join.is_cancelled() => log_task_exit!("client.abort_worker", &join),
                Ok(Err(err)) if !err.is_cancelled() => log_failure!(
                    WARN,
                    "client.abort_worker",
                    &err,
                    err.reason(),
                    "worker failed after shutdown deadline",
                    phase = phase
                ),
                _ => {}
            }
            Err(ClientError::Timeout(phase))
        }
    }
}

// Delayed requests belong to the session future. A protocol failure, a
// dropped caller or an early EOF must drop even a blocked control send.
fn with_controls<T, C>(
    session: impl Future<Output = T>,
    tx: mpsc::Sender<C>,
    mut controls: Vec<(Duration, C)>,
) -> impl Future<Output = T> {
    // Pin once per session, before building the scheduler future. Keeping
    // a large protocol future inline in each select branch can exhaust a
    // worker's stack during nested SDP and codec parsing in debug builds.
    let session = Box::pin(session);
    async move {
        if controls.is_empty() {
            drop(tx);
            return session.await;
        }
        controls.sort_by_key(|(after, _)| *after);
        let start = tokio::time::Instant::now();
        let schedule = async move {
            for (after, control) in controls {
                if let Some(delay) = after.checked_sub(start.elapsed()) {
                    tokio::time::sleep(delay).await;
                }
                // The receiver may stop accepting control before returning its report.
                if tx.send(control).await.is_err() {
                    tracing::debug!(
                        operation = "client.schedule",
                        code = "client.control_closed",
                        "Session ended before all scheduled controls could be sent"
                    );
                    return;
                }
            }
        };
        with_control_schedule(session, schedule).await
    }
}

async fn with_control_schedule<T>(
    mut session: std::pin::Pin<Box<impl Future<Output = T>>>,
    schedule: impl Future<Output = ()>,
) -> T {
    tokio::select! {
        biased;
        result = &mut session => result,
        () = schedule => session.await,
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
        // A closed control channel can mean the protocol already finished.
        // A full one must not delay the hard cancellation deadline.
        if let Err(mpsc::error::TrySendError::Full(_)) = tx.try_send(stop_cmd) {
            tracing::debug!(
                operation = "client.stop",
                code = "client.control_full",
                "stop command could not be queued, retaining hard cancellation deadline"
            );
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        hard_cancel.cancel();
    }))
}

#[track_caller]
fn join_result<T>(res: Result<ClientResult<T>, tokio::task::JoinError>) -> ClientResult<T> {
    match res {
        Ok(result) => result,
        Err(error) => Err(ClientError::task_failure(error)),
    }
}

async fn finish_sinks(
    completed: Vec<SinkCompletion>,
    has_recording: bool,
    cancel: CancellationToken,
    capture: Option<PreparedRecording>,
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
    files.extend(capture);
    if !files.is_empty() {
        // Dropping a blocking task's join handle only detaches it. Revoke this
        // batch until publish_recordings passes its final pre-install check.
        let commit = cancel.child_token();
        let _cancel_on_drop = commit.clone().drop_guard();
        join_result(tokio::task::spawn_blocking(move || publish_recordings(files, &commit)).await)?;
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
        TapRecording::default(),
    )
    .await
}

#[cfg(test)]
mod tests;
