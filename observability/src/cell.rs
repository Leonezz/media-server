//! Wait-free state projection cells:
//! - [`StateCell<T>`]: immediate atomic state replacement for discrete protocol transitions.
//! - [`ThrottledCell<T>`]: self-throttling state sampler safe to call directly on hot packet paths.

#[cfg(feature = "enabled")]
mod imp {
    use std::{
        fmt,
        sync::{
            Arc,
            atomic::{AtomicU64, Ordering},
        },
        time::{Duration, Instant},
    };

    use arc_swap::ArcSwapOption;

    use crate::clock::instant_to_ms;

    /// Wait-free cell for discrete protocol state transitions (e.g., `DtlsConnected`, `VideoConfig`).
    pub struct StateCell<T> {
        inner: ArcSwapOption<T>,
    }

    impl<T> Default for StateCell<T> {
        fn default() -> Self {
            Self::new()
        }
    }

    impl<T: fmt::Debug> fmt::Debug for StateCell<T> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("StateCell")
                .field("value", &self.inner.load())
                .finish()
        }
    }

    impl<T> StateCell<T> {
        pub fn new() -> Self {
            Self {
                inner: ArcSwapOption::from(None),
            }
        }

        pub fn with_initial(val: T) -> Self {
            Self {
                inner: ArcSwapOption::from(Some(Arc::new(val))),
            }
        }

        #[inline]
        pub fn set(&self, val: T) {
            self.inner.store(Some(Arc::new(val)));
        }

        #[inline]
        pub fn clear(&self) {
            self.inner.store(None);
        }

        #[inline]
        pub fn load_arc(&self) -> Option<Arc<T>> {
            self.inner.load_full()
        }

        #[inline]
        pub fn get_cloned(&self) -> Option<T>
        where
            T: Clone,
        {
            self.inner.load().as_ref().map(|arc| (**arc).clone())
        }
    }

    /// Self-throttling state cell for projecting mutable session-private state (`&mut self`)
    /// without timers or lock contention.
    ///
    /// Entry check is a single `Relaxed` atomic integer comparison; if `min_interval` has not
    /// elapsed yet, the sampling closure `f` is **not even invoked**.
    pub struct ThrottledCell<T> {
        next_sample_ms: AtomicU64,
        inner: ArcSwapOption<T>,
    }

    impl<T> Default for ThrottledCell<T> {
        fn default() -> Self {
            Self::new()
        }
    }

    impl<T: fmt::Debug> fmt::Debug for ThrottledCell<T> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("ThrottledCell")
                .field("value", &self.inner.load())
                .finish()
        }
    }

    impl<T> ThrottledCell<T> {
        pub fn new() -> Self {
            Self {
                next_sample_ms: AtomicU64::new(0),
                inner: ArcSwapOption::from(None),
            }
        }

        /// Force-write a state snapshot immediately, bypassing the rate gate.
        #[inline]
        pub fn set(&self, val: T) {
            self.inner.store(Some(Arc::new(val)));
        }

        /// Sample state via `f()` at most once per `min_interval`.
        #[inline]
        pub fn sample(&self, min_interval: Duration, f: impl FnOnce() -> T) {
            self.sample_at(Instant::now(), min_interval, f);
        }

        pub fn sample_at(&self, now: Instant, min_interval: Duration, f: impl FnOnce() -> T) {
            let now_ms = instant_to_ms(now);
            let next = self.next_sample_ms.load(Ordering::Relaxed);
            if now_ms < next {
                return;
            }
            let interval_ms = (min_interval.as_millis() as u64).max(1);
            if self
                .next_sample_ms
                .compare_exchange(
                    next,
                    now_ms.saturating_add(interval_ms),
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                )
                .is_ok()
            {
                self.inner.store(Some(Arc::new(f())));
            }
        }

        #[inline]
        pub fn load_arc(&self) -> Option<Arc<T>> {
            self.inner.load_full()
        }

        #[inline]
        pub fn get_cloned(&self) -> Option<T>
        where
            T: Clone,
        {
            self.inner.load().as_ref().map(|arc| (**arc).clone())
        }
    }
}

#[cfg(not(feature = "enabled"))]
mod imp {
    use std::{
        marker::PhantomData,
        sync::Arc,
        time::{Duration, Instant},
    };

    #[derive(Debug)]
    pub struct StateCell<T>(PhantomData<fn() -> T>);

    impl<T> Default for StateCell<T> {
        fn default() -> Self {
            Self::new()
        }
    }

    impl<T> StateCell<T> {
        pub const fn new() -> Self {
            Self(PhantomData)
        }
        #[inline(always)]
        pub fn with_initial(_val: T) -> Self {
            Self(PhantomData)
        }
        #[inline(always)]
        pub fn set(&self, _val: T) {}
        #[inline(always)]
        pub fn clear(&self) {}
        #[inline(always)]
        pub fn load_arc(&self) -> Option<Arc<T>> {
            None
        }
        #[inline(always)]
        pub fn get_cloned(&self) -> Option<T>
        where
            T: Clone,
        {
            None
        }
    }

    #[derive(Debug)]
    pub struct ThrottledCell<T>(PhantomData<fn() -> T>);

    impl<T> Default for ThrottledCell<T> {
        fn default() -> Self {
            Self::new()
        }
    }

    impl<T> ThrottledCell<T> {
        pub const fn new() -> Self {
            Self(PhantomData)
        }
        #[inline(always)]
        pub fn set(&self, _val: T) {}
        #[inline(always)]
        pub fn sample(&self, _min_interval: Duration, _f: impl FnOnce() -> T) {}
        #[inline(always)]
        pub fn sample_at(&self, _now: Instant, _min_interval: Duration, _f: impl FnOnce() -> T) {}
        #[inline(always)]
        pub fn load_arc(&self) -> Option<Arc<T>> {
            None
        }
        #[inline(always)]
        pub fn get_cloned(&self) -> Option<T>
        where
            T: Clone,
        {
            None
        }
    }
}

pub use imp::{StateCell, ThrottledCell};
