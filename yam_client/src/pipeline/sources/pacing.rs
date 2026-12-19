use std::time::{Duration, Instant};

use media_core::MediaFrame;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::cli::PaceMode;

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
            frame_info.timestamp.set_pts(pts).set_dts(dts);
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
