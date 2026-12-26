use crate::{RateStats, clock::instant_to_ms};
use arc_swap::{ArcSwapOption, AsRaw};
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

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
pub struct Buckets<const N: usize>([ArcSwapOption<Bucket>; N]);

impl<const N: usize> Default for Buckets<N> {
    fn default() -> Self {
        const { assert!(N > 0, "a sliding window needs at least one bucket") }
        Self(std::array::from_fn(|_| ArcSwapOption::empty()))
    }
}

impl<const N: usize> Buckets<N> {
    pub fn add(&self, sec: u64, value: u64) {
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

    pub fn sum(&self, min_sec: u64, now_sec: u64) -> u64 {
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
