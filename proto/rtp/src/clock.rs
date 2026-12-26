use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Anchors monotonic [`Instant`] timestamps to a wall-clock [`SystemTime`] reference so Sans-I/O
/// RTP/RTCP engines can compute RFC 3550 64-bit NTP timestamps without calling `SystemTime::now()`.
#[derive(Debug, Clone, Copy)]
pub struct ClockAnchor {
    pub mono: Instant,
    pub wall: SystemTime,
}

impl ClockAnchor {
    #[inline]
    pub const fn new(mono: Instant, wall: SystemTime) -> Self {
        Self { mono, wall }
    }

    #[inline]
    pub fn now() -> Self {
        Self {
            mono: Instant::now(),
            wall: SystemTime::now(),
        }
    }

    #[inline]
    pub fn wall_at(&self, now: Instant) -> SystemTime {
        if now >= self.mono {
            self.wall.checked_add(now - self.mono).unwrap_or(self.wall)
        } else {
            self.wall.checked_sub(self.mono - now).unwrap_or(UNIX_EPOCH)
        }
    }

    #[inline]
    pub fn reanchor_at(&self, now: Instant) -> Self {
        Self::new(now, self.wall_at(now))
    }
}

impl Default for ClockAnchor {
    fn default() -> Self {
        Self::now()
    }
}
