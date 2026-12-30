use std::time::{Duration, Instant};

use media_core::MediaFrame;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    cli::PaceMode,
    errors::{ClientError, ClientResult},
    pipeline::{MediaSourceHandle, SourceReport, join_result},
};

/// MPEG-TS has no per-sample duration. Estimate the missing tail once at
/// EOF from that track's last positive DTS interval, never from another track.
#[derive(Default)]
struct TrackTail {
    previous_dts: Option<u64>,
    cadence: Option<u64>,
    latest_without_duration: Option<u64>,
}

impl TrackTail {
    fn end(&self) -> ClientResult<u64> {
        match self.latest_without_duration {
            None => Ok(0),
            Some(timestamp) => timestamp
                .checked_add(self.cadence.unwrap_or(33_333_333))
                .ok_or_else(loop_clock_error),
        }
    }
}

/// Derive the repeat interval from selected samples. A global mvhd can
/// include unselected tracks, and the last decoded picture need not display last.
#[derive(Default)]
pub(super) struct LoopSpan {
    first_ns: Option<u64>,
    end_ns: u64,
    video: TrackTail,
    audio: TrackTail,
}

impl LoopSpan {
    pub(super) fn observe(&mut self, frame: &MediaFrame) -> ClientResult<()> {
        let (track, duration) = match frame {
            MediaFrame::Video { frame_info, .. } => {
                (&mut self.video, frame_info.timestamp.decode_duration_ns())
            }
            MediaFrame::Audio { frame_info, .. } => (&mut self.audio, frame_info.duration_nano),
            _ => return Ok(()),
        };
        let dts = frame.get_decode_timestamp_ns();
        let pts = frame.get_presentation_timestamp_ns();
        self.first_ns = Some(self.first_ns.map_or(dts.min(pts), |t| t.min(dts).min(pts)));
        if let Some(previous) = track.previous_dts.replace(dts)
            && dts > previous
        {
            track.cadence = Some(dts - previous);
        }
        let latest = dts.max(pts);
        if let Some(duration) = duration {
            let end = latest
                .checked_add(duration.get())
                .ok_or_else(loop_clock_error)?;
            self.end_ns = self.end_ns.max(end);
        } else {
            track.latest_without_duration =
                Some(track.latest_without_duration.unwrap_or(0).max(latest));
        }
        Ok(())
    }

    pub(super) fn next_offset(&self, offset: u64) -> ClientResult<u64> {
        let start = self.first_ns.ok_or_else(loop_clock_error)?;
        let end = self.end_ns.max(self.video.end()?).max(self.audio.end()?);
        let next = offset
            .checked_add(end - start)
            .ok_or_else(loop_clock_error)?;
        end.checked_add(next).ok_or_else(loop_clock_error)?;
        Ok(next)
    }
}

fn loop_clock_error() -> ClientError {
    ClientError::InvalidArgument(
        "file loop requires a nonempty media interval within the timestamp range".into(),
    )
}

/// Extract decode timestamp in nanoseconds for realtime pacing and loop continuity.
pub fn frame_timestamp_ns(frame: &MediaFrame) -> Option<u64> {
    match frame {
        MediaFrame::Video { frame_info, .. } => Some(frame_info.timestamp.dts()),
        MediaFrame::Audio { frame_info, .. } => Some(frame_info.timestamp_nano),
        _ => None,
    }
}

/// Shift every timestamp carried by `frame` forward by `delta_ns`.
pub fn shift_frame_timestamp(frame: &mut MediaFrame, delta_ns: u64) {
    match frame {
        MediaFrame::Video { frame_info, .. } => {
            let pts = frame_info.timestamp.pts().saturating_add(delta_ns);
            let dts = frame_info.timestamp.dts().saturating_add(delta_ns);
            frame_info.timestamp.set_timestamps(pts, dts);
        }
        MediaFrame::Audio { frame_info, .. } => {
            frame_info.timestamp_nano = frame_info.timestamp_nano.saturating_add(delta_ns);
        }
        MediaFrame::VideoConfig { timestamp_nano, .. }
        | MediaFrame::AudioConfig { timestamp_nano, .. }
        | MediaFrame::Metadata { timestamp_nano, .. } => {
            *timestamp_nano = timestamp_nano.saturating_add(delta_ns);
        }
    }
}

pub(super) struct FileSummary {
    pub kind: &'static str,
    pub bytes_received: u64,
    pub detail: serde_json::Value,
}

/// Keep blocking demux off the runtime and use one clock anchor across passes.
pub(super) fn spawn_reader(
    input: String,
    pace: PaceMode,
    cancel: CancellationToken,
    read_ahead: usize,
    read: impl FnOnce(mpsc::Sender<MediaFrame>, CancellationToken) -> ClientResult<FileSummary>
    + Send
    + 'static,
) -> MediaSourceHandle {
    let (tx, rx) = mpsc::channel(read_ahead * 2);
    let stop = cancel.child_token();
    let cancel = stop.clone();
    let task = tokio::spawn(async move {
        let started = Instant::now();
        let mut pacer = LoopPacer::new();
        let (raw_tx, mut raw_rx) = mpsc::channel(read_ahead);
        let reader_cancel = cancel.child_token();
        let stop_reader = reader_cancel.clone().drop_guard();
        let reader = tokio::task::spawn_blocking(move || read(raw_tx, reader_cancel));
        // The reader supplies one continuous timeline. Keep one wall-clock
        // anchor so the final sample of each pass is paced too.
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {}
            _ = tx.closed() => {}
            _ = async {
                while let Some(frame) = raw_rx.recv().await {
                    if !pacer.send(frame, pace, &cancel, &tx).await {
                        break;
                    }
                }
            } => {}
        }
        // Closing the receiver releases a blocked producer. Only the join
        // tells us whether it reached EOF, failed to demux or panicked.
        drop(raw_rx);
        // A stdin pipe can stay open with no more data. Stop its blocking
        // read before joining even when the output receiver was dropped.
        drop(stop_reader);
        let summary = join_result(reader.await)?;
        Ok(SourceReport {
            kind: summary.kind.into(),
            target: Some(input),
            frames_emitted: pacer.frames_emitted(),
            bytes_received: Some(summary.bytes_received),
            elapsed_ms: started.elapsed().as_millis() as u64,
            detail: Some(summary.detail),
        })
    });

    MediaSourceHandle {
        stop,
        rx,
        task,
        capabilities: Default::default(),
    }
}

/// Per-iteration realtime pacer & monotonic `--loop` timestamp rebase helper.
#[derive(Debug, Clone, Copy)]
pub struct LoopPacer {
    loop_wall_start: Instant,
    first_pts_ns: Option<u64>,
    last_rel_ns: u64,
    base_offset_ns: u64,
    frames_emitted: u64,
}

impl LoopPacer {
    pub fn new() -> Self {
        Self {
            loop_wall_start: Instant::now(),
            first_pts_ns: None,
            last_rel_ns: 0,
            base_offset_ns: 0,
            frames_emitted: 0,
        }
    }

    /// Begin a new loop pass after advancing `base_offset_ns` monotonically.
    pub fn start_next_loop(&mut self, tail_gap_ns: u64) {
        self.base_offset_ns = self
            .base_offset_ns
            .saturating_add(self.last_rel_ns)
            .saturating_add(tail_gap_ns);
        self.first_pts_ns = None;
        self.last_rel_ns = 0;
        self.loop_wall_start = Instant::now();
    }

    pub fn frames_emitted(&self) -> u64 {
        self.frames_emitted
    }

    /// A stop can interrupt either pacing or a full channel. Count media only
    /// after it has been accepted, including across repeated passes.
    pub async fn send(
        &mut self,
        mut frame: MediaFrame,
        pace: PaceMode,
        cancel: &CancellationToken,
        tx: &mpsc::Sender<MediaFrame>,
    ) -> bool {
        if !self.pace_and_shift(&mut frame, pace, cancel).await {
            return false;
        }
        let media = matches!(frame, MediaFrame::Video { .. } | MediaFrame::Audio { .. });
        tokio::select! {
            biased;
            _ = cancel.cancelled() => false,
            result = tx.send(frame) => {
                if result.is_ok() && media {
                    self.frames_emitted += 1;
                }
                result.is_ok()
            }
        }
    }

    /// Wait until `frame`'s presentation schedule when `pace == PaceMode::Realtime`,
    /// then shift timestamps cleanly across loop boundaries. Returns `false` if cancelled.
    async fn pace_and_shift(
        &mut self,
        frame: &mut MediaFrame,
        pace: PaceMode,
        cancel: &CancellationToken,
    ) -> bool {
        if let Some(dts_ns) = frame_timestamp_ns(frame) {
            let origin = *self.first_pts_ns.get_or_insert(dts_ns);
            let rel_ns = dts_ns.saturating_sub(origin);
            self.last_rel_ns = self.last_rel_ns.max(rel_ns);
            if pace == PaceMode::Realtime {
                let target_elapsed = Duration::from_nanos(rel_ns);
                let wall_elapsed = self.loop_wall_start.elapsed();
                if target_elapsed > wall_elapsed {
                    tokio::select! {
                        _ = cancel.cancelled() => return false,
                        _ = tokio::time::sleep(target_elapsed - wall_elapsed) => {}
                    }
                }
            }
            if self.base_offset_ns > origin {
                shift_frame_timestamp(frame, self.base_offset_ns - origin);
            } else if origin > self.base_offset_ns && self.base_offset_ns > 0 {
                // Keep timestamps monotonic relative to loop start.
                let shift = self.base_offset_ns;
                shift_frame_timestamp(frame, shift);
            }
        } else if self.base_offset_ns > 0 {
            shift_frame_timestamp(frame, self.base_offset_ns);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn closing_the_receiver_interrupts_an_idle_reader_before_join() {
        let cancel = CancellationToken::new();
        let source = spawn_reader(
            "-".into(),
            PaceMode::Asap,
            cancel.clone(),
            1,
            |_frames, stop| {
                // Keep the producer open, like a pipe waiting for more data.
                tokio::runtime::Handle::current().block_on(async {
                    tokio::time::timeout(Duration::from_secs(3), stop.cancelled())
                        .await
                        .expect("reader did not receive its stop signal");
                });
                Ok(FileSummary {
                    kind: "mp4",
                    bytes_received: 0,
                    detail: serde_json::Value::Null,
                })
            },
        );
        drop(source.rx);
        assert_eq!(source.task.await.unwrap().unwrap().frames_emitted, 0);
        assert!(!cancel.is_cancelled());
    }
}
