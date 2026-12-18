use std::time::{Duration, Instant};

use super::StallTracker;

const JITTER: Duration = Duration::from_millis(250);
// Infer sparse cadence down to 0.5 fps. Longer jumps are not evidence of a
// new frame rate and must not turn a seek into minutes of tolerated silence.
const MAX_FRAME_PERIOD: Duration = Duration::from_secs(2);
// A replay burst can contain many GOPs; at most two seconds can be credited.
const MAX_LEAD: Duration = Duration::from_secs(2);

/// Single-writer clock for one accepted video timeline. The paired tracker
/// belongs to the readable node. Neither headers, audio nor timed flushes
/// advance this clock.
#[derive(Debug, Default)]
pub struct VideoProgress {
    last: Option<(Instant, u64)>,
    previous_step: Option<Duration>,
    lead: Duration,
}

impl VideoProgress {
    /// Report a coded video sample exactly once, at the point of acceptance.
    /// Progress becomes measurable after the first positive DTS interval.
    pub fn observe_at(
        &mut self,
        now: Instant,
        dts_ns: u64,
        keyframe: bool,
        tracker: &StallTracker,
    ) {
        let Some((last_at, last_dts_ns)) = self.last else {
            self.last = Some((now, dts_ns));
            return;
        };
        let Some(elapsed) = now.checked_duration_since(last_at) else {
            return;
        };
        if dts_ns <= last_dts_ns {
            // Only a random access point can start a new decode timeline.
            // Repeated timestamps and late dependent frames are not progress.
            if keyframe && dts_ns < last_dts_ns {
                self.last = Some((now, dts_ns));
                self.previous_step = None;
                self.lead = Duration::ZERO;
            }
            return;
        }
        self.last = Some((now, dts_ns));
        let step = Duration::from_nanos(dts_ns - last_dts_ns);
        let prior = self
            .previous_step
            .replace(step)
            .filter(|&p| p <= MAX_FRAME_PERIOD);
        // A single DTS jump cannot establish a sparse frame rate. For the
        // first interval, the monotonic arrival gap must corroborate it.
        let reference = prior.unwrap_or(elapsed);
        let tolerance = if step <= MAX_FRAME_PERIOD && step <= reference.saturating_mul(2) {
            JITTER.max(step.min(reference) * 3)
        } else {
            JITTER
        };

        // Only contiguous media arriving faster than real time can cover a
        // future quiet interval. Consume elapsed time once and never bank
        // multiple cached GOPs or an arbitrarily long keyframe-free replay.
        self.lead =
            if keyframe || step > JITTER || prior.is_some_and(|p| step > p.saturating_mul(2)) {
                Duration::ZERO
            } else {
                (self.lead + step).saturating_sub(elapsed).min(MAX_LEAD)
            };
        tracker.video_beat_at(
            now,
            self.lead.as_millis() as u64,
            tolerance.as_millis() as u64,
        );
    }
}

#[cfg(test)]
mod tests {
    use crate::{StallStats, clock::process_epoch};

    use super::*;

    fn at(ms: u64) -> Instant {
        process_epoch() + Duration::from_millis(ms)
    }

    #[derive(Default)]
    struct Track {
        progress: VideoProgress,
        tracker: StallTracker,
    }

    impl Track {
        fn sample(&mut self, wall_ms: u64, dts_ms: u64, keyframe: bool) {
            self.progress
                .observe_at(at(wall_ms), dts_ms * 1_000_000, keyframe, &self.tracker);
        }

        fn read(&self, wall_ms: u64) -> StallStats {
            self.tracker.snapshot_if_started(at(wall_ms)).unwrap()
        }
    }

    #[test]
    fn batched_gops_cover_only_the_media_received_before_a_pause() {
        for gop_ms in [1000, 2000] {
            let mut track = Track::default();
            for batch in 0..5 {
                let start = batch * gop_ms;
                for i in 0..gop_ms / 40 {
                    // A batch takes several milliseconds to drain.
                    track.sample(start + i / 4, start + i * 40, i == 0);
                }
                assert_eq!(track.read(start + gop_ms - 1), StallStats::default());
            }
            let end = 5 * gop_ms;
            let paused = track.read(end + 1000);
            assert_eq!(paused.stall_count, 1);
            assert_eq!(paused.current_freeze_ms, 1040);
            assert_eq!(paused.total_stall_ms, 1040);
            track.sample(end + 1000, end, true);
            track.sample(end + 1000, end + 40, false);
            let resumed = track.read(end + 1000);
            assert_eq!(resumed.stall_count, 1);
            assert_eq!(resumed.current_freeze_ms, 0);
            assert_eq!(resumed.total_stall_ms, paused.total_stall_ms);
        }
    }

    #[test]
    fn sparse_video_needs_an_interval_and_expires_after_three_periods() {
        let mut track = Track::default();
        track.sample(0, 0, true);
        track.sample(500, 0, true);
        assert!(track.tracker.snapshot_if_started(at(999)).is_none());
        for i in 1..=4 {
            track.sample(i * 1000, i * 1000, true);
        }
        assert_eq!(track.read(7000), StallStats::default());
        assert_eq!(track.read(8000).current_freeze_ms, 4000);
    }

    #[test]
    fn duplicate_late_and_discontinuous_timestamps_cannot_create_lead() {
        let mut track = Track::default();
        track.sample(0, 0, true);
        track.sample(40, 40, false);
        track.sample(100, 40, true);
        track.sample(200, 20, false);
        track.sample(10, 80, false);
        assert_eq!(track.read(1040).current_freeze_ms, 1000);

        track.sample(1040, 3_600_000, true);
        let resumed = track.read(1040);
        assert_eq!(resumed.stall_count, 1);
        assert_eq!(resumed.total_stall_ms, 1000);
        assert_eq!(track.read(1340).current_freeze_ms, 300);

        // A backward seek gets a new baseline at a random access point.
        track.sample(1440, 0, true);
        track.sample(1480, 40, false);
        assert_eq!(track.read(1480).current_freeze_ms, 0);
        assert_eq!(track.read(1780).current_freeze_ms, 300);
    }

    #[test]
    fn a_large_first_dts_jump_does_not_imply_a_sparse_frame_rate() {
        let mut track = Track::default();
        track.sample(0, 0, true);
        track.sample(1000, 3_600_000, true);
        assert_eq!(track.read(1300).current_freeze_ms, 300);
    }

    #[test]
    fn instantaneous_replay_cannot_bank_multiple_gops() {
        let mut track = Track::default();
        for i in 0..250 {
            track.sample(0, i * 40, i % 25 == 0);
        }
        assert_eq!(track.read(1300).current_freeze_ms, 340);

        let mut no_boundary = Track::default();
        for i in 0..250 {
            no_boundary.sample(0, i * 40, i == 0);
        }
        assert_eq!(no_boundary.read(2300).current_freeze_ms, 300);
    }
}
