//! One supervisor owns input completion, premature output closure and shutdown.
//! The forwarding future only reserves and commits whole frames.
use std::time::{Duration, Instant};

use client_utils::errors::ClientUtilsError;
use futures::{StreamExt, stream::FuturesUnordered};
use media_core::MediaFrame;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use yams_diagnostics::log_failure;

use crate::{
    errors::{ClientError, ClientResult},
    tap::TapRecording,
};

use super::{
    MediaSinkHandle, MediaSinkSender, MediaSourceHandle, PipelineReport, SinkCompletion, SinkKind,
    SourceReport, finish_sinks, join_stoppable,
};

enum ForwardEnd {
    Eof,
    Limit,
    OutputClosed(usize),
    Failed(ClientUtilsError),
}

async fn forward(
    input: &mut mpsc::Receiver<MediaFrame>,
    outputs: &[MediaSinkSender],
    max_frames: Option<u64>,
    frames: &mut u64,
) -> ForwardEnd {
    let mut permits = Vec::with_capacity(outputs.len());
    while max_frames.is_none_or(|max| *frames < max) {
        let Some(frame) = input.recv().await else {
            return ForwardEnd::Eof;
        };
        // No await after the final reservation. A deadline cannot split a
        // single frame across outputs, even if a preceding output was full.
        for (index, tx) in outputs.iter().enumerate() {
            match tx.reserve(&frame).await {
                Ok(permit) => permits.push(permit),
                Err(ClientUtilsError::SinkClosed) => return ForwardEnd::OutputClosed(index),
                Err(error) => return ForwardEnd::Failed(error),
            }
        }
        let last = permits.pop().expect("nonempty output set");
        for permit in permits.drain(..) {
            permit.send(frame.clone());
        }
        *frames += u64::from(matches!(
            frame,
            MediaFrame::Video { .. } | MediaFrame::Audio { .. }
        ));
        last.send(frame);
    }
    ForwardEnd::Limit
}

enum Completion {
    Source(ClientResult<SourceReport>),
    Sink(usize, ClientResult<Box<SinkCompletion>>),
}

#[derive(Default)]
struct Outcomes {
    source: Option<SourceReport>,
    sinks: Vec<Option<SinkCompletion>>,
    error: Option<ClientError>,
    cancelled: Option<ClientError>,
    premature_close: bool,
}

impl Outcomes {
    // Success reports keep CLI order. Failure precedence follows observation
    // order, with cancellation and an unexplained early close as fallbacks.
    fn record(
        &mut self,
        completion: Completion,
        allow_stopped_source: bool,
        started: Instant,
    ) -> bool {
        let (error, output) = match completion {
            Completion::Source(Ok(report)) => {
                self.source = Some(report);
                return false;
            }
            Completion::Source(Err(err)) if allow_stopped_source && err.is_cancelled() => {
                self.source = Some(SourceReport {
                    kind: "stopped".into(),
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    ..Default::default()
                });
                return false;
            }
            Completion::Sink(index, Ok(report)) => {
                self.sinks[index] = Some(*report);
                return false;
            }
            Completion::Source(Err(err)) => (err, None),
            Completion::Sink(index, Err(err)) => (err, Some(index + 1)),
        };
        if error.is_cancelled() {
            self.cancelled.get_or_insert(error);
        } else if self.error.is_some() {
            log_failure!(
                WARN,
                "client.pipeline_cleanup",
                &error,
                error.reason(),
                "additional worker failed during pipeline shutdown",
                worker = if output.is_some() { "sink" } else { "source" },
                output = output
            );
        } else {
            self.error = Some(error);
        }
        true
    }

    fn finish(self) -> ClientResult<(SourceReport, Vec<SinkCompletion>)> {
        if let Some(err) = self.error {
            return Err(err);
        }
        if self.premature_close {
            return Err(ClientError::SinkClosed);
        }
        if let Some(err) = self.cancelled {
            return Err(err);
        }
        Ok((
            self.source.expect("source joined"),
            self.sinks
                .into_iter()
                .map(|s| s.expect("sink joined"))
                .collect(),
        ))
    }
}

pub(crate) async fn run_with_tap(
    mut source: MediaSourceHandle,
    sinks: Vec<MediaSinkHandle>,
    duration: Option<Duration>,
    max_frames: Option<u64>,
    cancel: CancellationToken,
    tap: TapRecording,
) -> ClientResult<PipelineReport> {
    let started = Instant::now();
    let has_recording = sinks
        .iter()
        .any(|s| matches!(s.kind, SinkKind::Recording { .. }));
    let limit_stop_tokens: Vec<_> = sinks
        .iter()
        .filter_map(|s| match &s.kind {
            SinkKind::Recording { stop } | SinkKind::Streamed { stop } => Some(stop.clone()),
            _ => None,
        })
        .collect();
    let abort_tokens: Vec<_> = sinks
        .iter()
        .enumerate()
        .filter_map(|(index, s)| match &s.kind {
            SinkKind::Network { abort } => Some((index, abort.clone())),
            _ => None,
        })
        .collect();
    let abort = |closing: Option<usize>| {
        // A network worker may drop its receiver before its final handshake
        // (e.g. WHIP DELETE). Abort siblings before EOF, but give the owner
        // its normal bounded stop interval to finish and report the cause.
        for (index, token) in &abort_tokens {
            if Some(*index) != closing {
                token.cancel();
            }
        }
        source.stop.cancel();
        cancel.cancel();
    };
    let mut outcomes = Outcomes {
        sinks: (0..sinks.len()).map(|_| None).collect(),
        ..Default::default()
    };
    let mut outputs = Vec::with_capacity(sinks.len());
    let mut workers = FuturesUnordered::new();
    for (idx, sink) in sinks.into_iter().enumerate() {
        let (tx, join) = sink.split(&cancel);
        outputs.push(tx);
        workers.push(futures::future::Either::Left(async move {
            Completion::Sink(idx, join.await.map(Box::new))
        }));
    }
    let stop = &source.stop;
    workers.push(futures::future::Either::Right(async move {
        Completion::Source(join_stoppable(source.task, stop, "stopping source").await)
    }));

    let mut frames_forwarded = 0;
    let mut limit_stopped = false;
    if let Some(d) = duration
        && let Err(err) = super::validate_timeout("duration", d)
    {
        outcomes.error = Some(err);
        abort(None);
    } else if outputs.is_empty() {
        limit_stopped = true;
        source.stop.cancel();
    } else {
        // Watch every receiver throughout recv, reserve AND the interval
        // between channel EOF and the producer's actual completion.
        let closed = futures::future::select_all(outputs.iter().map(|tx| Box::pin(tx.closed())));
        let limit = async {
            match duration {
                Some(t) => tokio::time::sleep(t).await,
                None => std::future::pending().await,
            }
        };
        let pump = forward(&mut source.rx, &outputs, max_frames, &mut frames_forwarded);
        tokio::pin!(closed, limit, pump);
        let mut eof = false;
        while !eof || outcomes.source.is_none() {
            let end = tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                _ = &mut limit => ForwardEnd::Limit,
                Some(done) = workers.next() => {
                    let output = match &done {
                        Completion::Source(_) => None,
                        Completion::Sink(index, _) => Some(*index),
                    };
                    if outcomes.record(done, limit_stopped && !cancel.is_cancelled(), started) {
                        abort(None);
                        break;
                    }
                    let Some(index) = output else { continue };
                    ForwardEnd::OutputClosed(index)
                }
                error = tap.write_failure() => {
                    outcomes.error = Some(error);
                    abort(None);
                    break;
                }
                (_, index, _) = &mut closed => ForwardEnd::OutputClosed(index),
                end = &mut pump, if !eof => end,
            };
            match end {
                ForwardEnd::Eof => eof = true,
                ForwardEnd::Limit => {
                    limit_stopped = true;
                    source.stop.cancel();
                    break;
                }
                ForwardEnd::Failed(error) => {
                    outcomes.error = Some(error.into());
                    abort(None);
                    break;
                }
                ForwardEnd::OutputClosed(index) => {
                    outcomes.premature_close = !cancel.is_cancelled();
                    if outcomes.premature_close {
                        abort(Some(index));
                    }
                    break;
                }
            }
        }
    }

    if limit_stopped && frames_forwarded == 0 && !cancel.is_cancelled() {
        for token in &limit_stop_tokens {
            token.cancel();
        }
    }

    // Release senders only after successful input EOF, requested stop, or
    // signalling a hard abort. Always reap every worker before publishing.
    source.rx.close();
    drop(outputs);
    while !workers.is_empty() {
        let done = tokio::select! {
            biased;
            Some(done) = workers.next() => done,
            error = tap.write_failure(), if outcomes.error.is_none() => {
                outcomes.error = Some(error);
                abort(None);
                continue;
            }
        };
        if outcomes.record(done, limit_stopped && !cancel.is_cancelled(), started)
            && (!cancel.is_cancelled() || outcomes.error.is_some())
        {
            abort(None);
        }
    }
    drop(workers);
    let result = outcomes.finish().and_then(|finished| {
        // A duration limit is a normal stop for a probe. A requested recording
        // needs media. An explicit zero frame limit requests no output at all.
        if limit_stopped
            && max_frames != Some(0)
            && frames_forwarded == 0
            && !limit_stop_tokens.is_empty()
            && !cancel.is_cancelled()
        {
            return Err(ClientError::EmptyRecording);
        }
        Ok(finished)
    });
    let (source, completed) = match result {
        Ok(result) => result,
        Err(primary) => {
            // A tap can fail during drain, after another worker has failed.
            // Close its staging file without ever publishing a partial batch.
            if let Err(error) = tap.finish().await {
                if primary.is_cancelled() {
                    return Err(error);
                }
                log_failure!(
                    WARN,
                    "client.tap_cleanup",
                    &error,
                    error.reason(),
                    "Packet capture also failed during pipeline shutdown"
                );
            }
            return Err(primary);
        }
    };
    let capture = tap.finish().await?;
    let sinks = finish_sinks(completed, has_recording, cancel, capture).await?;
    Ok(PipelineReport {
        source,
        sinks,
        frames_forwarded,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}
