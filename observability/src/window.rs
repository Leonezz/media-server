//! Lock-free in-process time-series instruments evaluated lazily against wall-clock `Instant`:
//! - [`Counter`]: monotonic counter (`0` bytes when `enabled` feature is off).
//! - [`RateWindow`]: 1-second bucketed sliding rate meter (`fps`, `kbps`, `pps`) with automatic decay to `0.0`.
//! - [`StallTracker`]: 60-second arrival-gap / freeze detector tracking completed and ongoing stalls.
//! - [`VideoProgress`]: per-video-track progress across paced and batched arrivals.
//! - [`LatencyWindow`]: segmented pipeline / PLI-recovery latency tracker (`min`/`avg`/`p95`/`max`).

use serde::{Deserialize, Serialize};

#[cfg(feature = "enabled")]
mod video;
#[cfg(not(feature = "enabled"))]
pub use imp::VideoProgress;
#[cfg(feature = "enabled")]
pub use video::VideoProgress;

#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct RateStats {
    pub total: u64,
    pub per_sec: f64,
}

impl RateStats {
    /// Convert a byte-rate (`bytes/s`) into kilobits per second (`kbps`).
    #[inline]
    pub fn kbps(&self) -> f64 {
        (self.per_sec * 8.0) / 1000.0
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct StallStats {
    pub stall_count: u64,
    pub total_stall_ms: u64,
    pub max_stall_ms: u64,
    /// Duration of an actively ongoing freeze if `now - last_beat > threshold_ms`, else `0`.
    pub current_freeze_ms: u64,
    /// Fraction of time spent stalled in the recent 60-second window (`0.0..=1.0`).
    pub stall_ratio_60s: f64,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct LatencyStats {
    pub count: u64,
    pub last_ms: f64,
    pub min_ms: f64,
    pub avg_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
}

// ============================================================================
// Enabled implementation
// ============================================================================
#[cfg(feature = "enabled")]
mod imp {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicU64, Ordering},
        },
        time::{Duration, Instant},
    };

    use arc_swap::{ArcSwapOption, AsRaw};

    use crate::clock::instant_to_ms;

    use super::{LatencyStats, RateStats, StallStats};

    #[derive(Debug, Default)]
    pub struct Counter(AtomicU64);

    impl Counter {
        pub const fn new() -> Self {
            Self(AtomicU64::new(0))
        }

        #[inline]
        pub fn inc(&self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }

        #[inline]
        pub fn add(&self, n: u64) {
            self.0.fetch_add(n, Ordering::Relaxed);
        }

        #[inline]
        pub fn get(&self) -> u64 {
            self.0.load(Ordering::Relaxed)
        }
    }

    const RATE_BUCKETS: usize = 8;
    const RATE_WINDOW_SECS: u64 = 5;

    #[derive(Debug)]
    struct Bucket {
        sec: u64,
        sum: AtomicU64,
    }

    /// A slot publishes the second and its initial count together. A writer
    /// holding an old generation can only update that expired generation.
    #[derive(Debug)]
    struct Buckets<const N: usize>([ArcSwapOption<Bucket>; N]);

    impl<const N: usize> Default for Buckets<N> {
        fn default() -> Self {
            Self(std::array::from_fn(|_| ArcSwapOption::empty()))
        }
    }

    impl<const N: usize> Buckets<N> {
        fn add(&self, sec: u64, value: u64) {
            let slot = &self.0[(sec as usize) % N];
            let mut current = slot.load();
            loop {
                if let Some(bucket) = current.as_ref() {
                    if bucket.sec == sec {
                        bucket.sum.fetch_add(value, Ordering::Relaxed);
                        return;
                    }
                    if bucket.sec > sec {
                        // Out-of-order event outside the retained time range.
                        return;
                    }
                }
                let next = Arc::new(Bucket {
                    sec,
                    sum: AtomicU64::new(value),
                });
                let previous = slot.compare_and_swap(&current, Some(next));
                if previous.as_raw() == current.as_raw() {
                    return;
                }
                current = previous;
            }
        }

        fn sum(&self, min_sec: u64, now_sec: u64) -> u64 {
            let mut sum = 0_u64;
            for slot in &self.0 {
                let current = slot.load();
                if let Some(bucket) = current.as_ref()
                    && (min_sec..=now_sec).contains(&bucket.sec)
                {
                    sum = sum.saturating_add(bucket.sum.load(Ordering::Relaxed));
                }
            }
            sum
        }
    }

    #[test]
    fn a_delayed_writer_keeps_its_original_bucket() {
        let buckets = Buckets::<1>::default();
        let slot = &buckets.0[0];
        assert!(slot.load().is_none());
        buckets.add(1, 4);
        let held = slot.load();
        buckets.add(1, 7);
        assert_eq!(held.as_raw(), slot.load().as_raw());

        // Pause a writer after it selected the old second, reuse the slot,
        // then allow the pending increment to complete.
        buckets.add(2, 13);
        let old = held.as_ref().unwrap();
        old.sum.fetch_add(5, Ordering::Relaxed);
        assert_eq!((old.sec, old.sum.load(Ordering::Relaxed)), (1, 16));
        assert_eq!(buckets.sum(1, 2), 13);
        assert_eq!(buckets.sum(1, 1), 0);
    }

    /// Lock-free 5-second sliding rate window backed by 8 atomic 1-second buckets.
    #[derive(Debug, Default)]
    pub struct RateWindow {
        total: AtomicU64,
        first_ms: AtomicU64,
        buckets: Buckets<RATE_BUCKETS>,
    }

    impl RateWindow {
        pub fn new() -> Self {
            Self::default()
        }

        #[inline]
        pub fn add(&self, n: u64) {
            self.add_at(n, Instant::now());
        }

        pub fn add_at(&self, n: u64, now: Instant) {
            if n == 0 {
                return;
            }
            let now_ms = instant_to_ms(now);
            let _ = self
                .first_ms
                .compare_exchange(0, now_ms, Ordering::Relaxed, Ordering::Relaxed);
            self.total.fetch_add(n, Ordering::Relaxed);

            let sec = (now_ms / 1000).saturating_add(1);
            self.buckets.add(sec, n);
        }

        #[inline]
        pub fn total(&self) -> u64 {
            self.total.load(Ordering::Relaxed)
        }

        pub fn snapshot(&self, now: Instant) -> RateStats {
            let total = self.total.load(Ordering::Relaxed);
            let first_ms = self.first_ms.load(Ordering::Relaxed);
            if first_ms == 0 || total == 0 {
                return RateStats {
                    total,
                    per_sec: 0.0,
                };
            }

            let now_ms = instant_to_ms(now);
            let now_sec = (now_ms / 1000).saturating_add(1);
            let subsec_s = ((now_ms % 1000) as f64) / 1000.0;
            let min_sec = now_sec.saturating_sub(RATE_WINDOW_SECS);

            let window_sum = self.buckets.sum(min_sec, now_sec);

            let max_span_s = (RATE_WINDOW_SECS as f64) + subsec_s;
            let alive_s = ((now_ms.saturating_sub(first_ms)) as f64 / 1000.0).max(0.25);
            let denom = alive_s.min(max_span_s);

            RateStats {
                total,
                per_sec: if denom > 0.0 {
                    (window_sum as f64) / denom
                } else {
                    0.0
                },
            }
        }
    }

    const STALL_BUCKETS: usize = 64;
    const STALL_WINDOW_SECS: u64 = 60;

    /// Lock-free 60-second stall / freeze detector with live ongoing-freeze evaluation.
    #[derive(Debug)]
    pub struct StallTracker {
        first_beat_ms: AtomicU64,
        last_beat_ms: AtomicU64,
        last_threshold_ms: AtomicU64,
        stall_count: AtomicU64,
        total_stall_ms: AtomicU64,
        max_stall_ms: AtomicU64,
        buckets: Buckets<STALL_BUCKETS>,
    }

    impl Default for StallTracker {
        fn default() -> Self {
            Self {
                first_beat_ms: AtomicU64::new(0),
                last_beat_ms: AtomicU64::new(0),
                last_threshold_ms: AtomicU64::new(200),
                stall_count: AtomicU64::new(0),
                total_stall_ms: AtomicU64::new(0),
                max_stall_ms: AtomicU64::new(0),
                buckets: Buckets::default(),
            }
        }
    }

    impl StallTracker {
        pub fn new() -> Self {
            Self::default()
        }

        #[inline]
        pub fn beat(&self, threshold_ms: u64) {
            self.beat_at(Instant::now(), threshold_ms);
        }

        pub fn beat_at(&self, now: Instant, threshold_ms: u64) {
            let now_ms = instant_to_ms(now);
            let thresh = threshold_ms.max(1);
            let _ = self.first_beat_ms.compare_exchange(
                0,
                now_ms,
                Ordering::Relaxed,
                Ordering::Relaxed,
            );

            let prev_ms = self.last_beat_ms.fetch_max(now_ms, Ordering::AcqRel);
            if now_ms < prev_ms {
                return;
            }
            self.last_threshold_ms.store(thresh, Ordering::Relaxed);
            if prev_ms == 0 || now_ms == prev_ms {
                return;
            }

            self.record_gap(prev_ms, now_ms, thresh);
        }

        /// Only VideoProgress writes this track. A burst can cover playback
        /// beyond its arrival, but cannot retroactively cover a preceding gap.
        pub(super) fn video_beat_at(&self, now: Instant, lead_ms: u64, tolerance_ms: u64) {
            let now_ms = instant_to_ms(now);
            let previous_end = self
                .last_beat_ms
                .swap(now_ms.saturating_add(lead_ms), Ordering::AcqRel);
            let previous_tolerance = self.last_threshold_ms.swap(tolerance_ms, Ordering::Relaxed);
            if previous_end == 0 {
                self.first_beat_ms.store(now_ms, Ordering::Relaxed);
            } else {
                self.record_gap(previous_end, now_ms, previous_tolerance);
            }
        }

        fn record_gap(&self, prev_ms: u64, now_ms: u64, threshold_ms: u64) {
            let gap_ms = now_ms.saturating_sub(prev_ms);
            if gap_ms > threshold_ms {
                self.stall_count.fetch_add(1, Ordering::Relaxed);
                self.total_stall_ms.fetch_add(gap_ms, Ordering::Relaxed);
                self.max_stall_ms.fetch_max(gap_ms, Ordering::Relaxed);
                self.distribute_stall_ms(prev_ms, now_ms);
            }
        }

        fn distribute_stall_ms(&self, start_ms: u64, end_ms: u64) {
            // Clamp bucket walk to the most recent 60s window
            let clamped_start = start_ms.max(end_ms.saturating_sub(STALL_WINDOW_SECS * 1000));
            let mut cur = clamped_start;
            while cur < end_ms {
                let sec_idx = cur / 1000;
                let next_sec_boundary = ((sec_idx + 1) * 1000).min(end_ms);
                let slice_ms = next_sec_boundary - cur;
                let sec = sec_idx.saturating_add(1);
                self.buckets.add(sec, slice_ms);
                cur = next_sec_boundary;
            }
        }

        pub fn snapshot(&self, now: Instant) -> StallStats {
            self.snapshot_if_started(now).unwrap_or_default()
        }

        /// Unmeasured progress is distinct from a measured, healthy stream.
        pub fn snapshot_if_started(&self, now: Instant) -> Option<StallStats> {
            let first_ms = self.first_beat_ms.load(Ordering::Relaxed);
            let last_ms = self.last_beat_ms.load(Ordering::Acquire);
            if first_ms == 0 || last_ms == 0 {
                return None;
            }

            let now_ms = instant_to_ms(now);
            let thresh = self.last_threshold_ms.load(Ordering::Relaxed).max(1);
            let now_sec = (now_ms / 1000).saturating_add(1);
            let min_sec = now_sec.saturating_sub(STALL_WINDOW_SECS - 1);

            let mut window_stall_ms = self.buckets.sum(min_sec, now_sec);

            // Include actively ongoing freeze even if no new packets have arrived!
            let ongoing_gap = now_ms.saturating_sub(last_ms);
            let current_freeze_ms = if ongoing_gap > thresh { ongoing_gap } else { 0 };
            let window_ms = STALL_WINDOW_SECS * 1000;
            if current_freeze_ms > 0 {
                window_stall_ms = window_stall_ms.saturating_add(current_freeze_ms.min(window_ms));
            }

            let mut max_stall_ms = self.max_stall_ms.load(Ordering::Relaxed);
            let mut total_stall_ms = self.total_stall_ms.load(Ordering::Relaxed);
            let mut stall_count = self.stall_count.load(Ordering::Relaxed);
            if current_freeze_ms > 0 {
                max_stall_ms = max_stall_ms.max(current_freeze_ms);
                total_stall_ms = total_stall_ms.saturating_add(current_freeze_ms);
                stall_count = stall_count.saturating_add(1);
            }

            let alive_ms = now_ms.saturating_sub(first_ms).clamp(1, window_ms);
            let stall_ratio_60s = ((window_stall_ms as f64) / (alive_ms as f64)).clamp(0.0, 1.0);

            Some(StallStats {
                stall_count,
                total_stall_ms,
                max_stall_ms,
                current_freeze_ms,
                stall_ratio_60s,
            })
        }
    }

    const LATENCY_RING_LEN: usize = 64;

    /// Segmented latency sampler (`min`, `avg`, `p95`, `max`, `last`).
    pub struct LatencyWindow {
        count: AtomicU64,
        sum_us: AtomicU64,
        last_us: AtomicU64,
        min_us: AtomicU64,
        max_us: AtomicU64,
        ring: [AtomicU64; LATENCY_RING_LEN],
    }

    impl std::fmt::Debug for LatencyWindow {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("LatencyWindow")
                .field("count", &self.count.load(Ordering::Relaxed))
                .finish()
        }
    }

    impl Default for LatencyWindow {
        fn default() -> Self {
            Self {
                count: AtomicU64::new(0),
                sum_us: AtomicU64::new(0),
                last_us: AtomicU64::new(0),
                min_us: AtomicU64::new(u64::MAX),
                max_us: AtomicU64::new(0),
                ring: std::array::from_fn(|_| AtomicU64::new(0)),
            }
        }
    }

    impl LatencyWindow {
        pub fn new() -> Self {
            Self::default()
        }

        pub fn record(&self, d: Duration) {
            let us = d.as_micros().min(u64::MAX as u128) as u64;
            let idx = self.count.fetch_add(1, Ordering::Relaxed);
            self.sum_us.fetch_add(us, Ordering::Relaxed);
            self.last_us.store(us, Ordering::Relaxed);
            self.min_us.fetch_min(us, Ordering::Relaxed);
            self.max_us.fetch_max(us, Ordering::Relaxed);
            self.ring[(idx as usize) % LATENCY_RING_LEN].store(us, Ordering::Relaxed);
        }

        pub fn snapshot(&self) -> LatencyStats {
            let count = self.count.load(Ordering::Relaxed);
            if count == 0 {
                return LatencyStats::default();
            }
            let sum_us = self.sum_us.load(Ordering::Relaxed);
            let last_us = self.last_us.load(Ordering::Relaxed);
            let min_us = self.min_us.load(Ordering::Relaxed);
            let max_us = self.max_us.load(Ordering::Relaxed);

            let sample_len = (count as usize).min(LATENCY_RING_LEN);
            let mut samples = Vec::with_capacity(sample_len);
            for slot in self.ring.iter().take(sample_len) {
                samples.push(slot.load(Ordering::Relaxed));
            }
            samples.sort_unstable();
            let p95_idx = ((sample_len as f64 * 0.95).ceil() as usize)
                .saturating_sub(1)
                .min(sample_len - 1);
            let p95_us = samples[p95_idx];
            // Both backends describe the same rolling sample. Build HDR off the writer path.
            #[cfg(feature = "histograms")]
            let p95_us = hdrhistogram::Histogram::<u64>::new(2)
                .ok()
                .and_then(|mut h| {
                    for us in samples {
                        h.record(us).ok()?;
                    }
                    Some(h.value_at_quantile(0.95))
                })
                .unwrap_or(p95_us);

            LatencyStats {
                count,
                last_ms: (last_us as f64) / 1000.0,
                min_ms: (min_us as f64) / 1000.0,
                avg_ms: (sum_us as f64) / (count as f64) / 1000.0,
                p95_ms: (p95_us as f64) / 1000.0,
                max_ms: (max_us as f64) / 1000.0,
            }
        }
    }
}

// ============================================================================
// Disabled ZST implementation (0 bytes, 0 runtime cost, 0 #[cfg] in callers)
// ============================================================================
#[cfg(not(feature = "enabled"))]
mod imp {
    use std::time::{Duration, Instant};

    use super::{LatencyStats, RateStats, StallStats};

    #[derive(Debug, Default, Clone, Copy)]
    pub struct Counter;

    impl Counter {
        pub const fn new() -> Self {
            Self
        }
        #[inline(always)]
        pub fn inc(&self) {}
        #[inline(always)]
        pub fn add(&self, _n: u64) {}
        #[inline(always)]
        pub fn get(&self) -> u64 {
            0
        }
    }

    #[derive(Debug, Default, Clone, Copy)]
    pub struct RateWindow;

    impl RateWindow {
        pub const fn new() -> Self {
            Self
        }
        #[inline(always)]
        pub fn add(&self, _n: u64) {}
        #[inline(always)]
        pub fn add_at(&self, _n: u64, _now: Instant) {}
        #[inline(always)]
        pub fn total(&self) -> u64 {
            0
        }
        #[inline(always)]
        pub fn snapshot(&self, _now: Instant) -> RateStats {
            RateStats::default()
        }
    }

    #[derive(Debug, Default, Clone, Copy)]
    pub struct StallTracker;

    impl StallTracker {
        pub const fn new() -> Self {
            Self
        }
        #[inline(always)]
        pub fn beat(&self, _threshold_ms: u64) {}
        #[inline(always)]
        pub fn beat_at(&self, _now: Instant, _threshold_ms: u64) {}
        #[inline(always)]
        pub fn snapshot(&self, _now: Instant) -> StallStats {
            StallStats::default()
        }
        #[inline(always)]
        pub fn snapshot_if_started(&self, _now: Instant) -> Option<StallStats> {
            None
        }
    }

    #[derive(Debug, Default, Clone, Copy)]
    pub struct VideoProgress;

    impl VideoProgress {
        #[inline(always)]
        pub fn observe_at(
            &mut self,
            _now: Instant,
            _dts_ns: u64,
            _keyframe: bool,
            _tracker: &StallTracker,
        ) {
        }
    }

    #[derive(Debug, Default, Clone, Copy)]
    pub struct LatencyWindow;

    impl LatencyWindow {
        pub const fn new() -> Self {
            Self
        }
        #[inline(always)]
        pub fn record(&self, _d: Duration) {}
        #[inline(always)]
        pub fn snapshot(&self) -> LatencyStats {
            LatencyStats::default()
        }
    }
}

pub use imp::{Counter, LatencyWindow, RateWindow, StallTracker};

#[cfg(all(test, feature = "enabled"))]
mod tests {
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        thread,
        time::Duration,
    };

    use crate::clock::process_epoch;

    use super::{RateWindow, StallTracker};

    #[test]
    fn concurrent_rollovers_count_every_writer_in_the_new_second() {
        const WRITERS: usize = 3;
        // instant_to_ms is one-based. Reuse the same slot exactly eight
        // seconds later, outside the five-second averaging window.
        let start = process_epoch() + Duration::from_millis(999);
        let now = start + Duration::from_secs(8);
        let windows: Vec<_> = (0..256)
            .map(|_| {
                let window = RateWindow::new();
                window.add_at(1, start);
                (window, AtomicUsize::new(0))
            })
            .collect();
        thread::scope(|scope| {
            for _ in 0..WRITERS {
                scope.spawn(|| {
                    for (window, ready) in &windows {
                        // Encourage simultaneous rollovers without depending on
                        // the scheduler or blocking a single-core test runner.
                        ready.fetch_add(1, Ordering::Relaxed);
                        for _ in 0..256 {
                            if ready.load(Ordering::Relaxed) == WRITERS {
                                break;
                            }
                            std::hint::spin_loop();
                        }
                        window.add_at(5, now);
                    }
                });
            }
        });
        for (window, _) in windows {
            let reading = window.snapshot(now);
            assert_eq!(reading.total, 1 + 5 * WRITERS as u64);
            assert_eq!(reading.per_sec, WRITERS as f64);
        }
    }

    #[test]
    fn stale_writes_only_update_the_lifetime_total() {
        let start = process_epoch() + Duration::from_millis(999);
        let now = start + Duration::from_secs(8);
        let window = RateWindow::new();
        let bytes = 5 * (1_u64 << 40);
        window.add_at(42, start);
        window.add_at(bytes, now);
        window.add_at(33, start);
        let reading = window.snapshot(now);
        assert_eq!(reading.total, bytes + 75);
        assert_eq!(reading.per_sec, bytes as f64 / 5.0);
    }

    #[test]
    fn late_beats_cannot_rewind_the_stall_clock_or_replace_its_threshold() {
        let tracker = StallTracker::new();
        let at = |ms| process_epoch() + Duration::from_millis(ms);
        tracker.beat_at(at(1000), 200);
        tracker.beat_at(at(1100), 200);
        tracker.beat_at(at(500), 10);
        assert_eq!(tracker.snapshot(at(1200)).current_freeze_ms, 0);
        tracker.beat_at(at(1200), 200);
        assert_eq!(tracker.snapshot(at(1200)).stall_count, 0);
    }

    #[test]
    fn stall_ratio_excludes_the_previous_generation_of_a_reused_slot() {
        let tracker = StallTracker::new();
        let start = process_epoch() + Duration::from_millis(999);
        tracker.beat_at(start, 20);
        tracker.beat_at(start + Duration::from_millis(400), 20);
        let next = start + Duration::from_secs(64);
        tracker.beat_at(next, 65_000);
        let end = next + Duration::from_millis(125);
        tracker.beat_at(end, 20);
        let stats = tracker.snapshot(end);
        assert_eq!(stats.stall_count, 2);
        assert_eq!(stats.total_stall_ms, 525);
        assert_eq!(stats.stall_ratio_60s, 125.0 / 60_000.0);
    }
}
