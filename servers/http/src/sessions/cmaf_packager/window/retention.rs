//! The live timeline, HLS publication promises and cached byte ownership
//! have different lifetimes. Only the timeline is enumerated in a manifest.
use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use mp4_adapter::cmaf::{CmafPartMeta, CmafSegment, CmafTrackSpans};
use tokio::time::Instant;
use tokio_util::bytes::Bytes;

use super::{CmafWindow, TransportSegment};

const MAX_WINDOW_SEGMENTS: usize = 4_096;
const MAX_WINDOW_PARTS: usize = 32_768;
pub(crate) const MAX_WINDOW_BYTES: usize = 256 * 1024 * 1024;
const HLS_MIN_TARGETS: u64 = 3;
const NS_PER_SECOND: u64 = 1_000_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum WindowLimit {
    #[error("segment window would exceed {MAX_WINDOW_SEGMENTS} visible and retained segments")]
    Segments,
    #[error("segment window would exceed {MAX_WINDOW_PARTS} cached parts")]
    Parts,
    #[error("segment window would exceed {MAX_WINDOW_BYTES} bytes of cached media")]
    Bytes,
    #[error("MPEG-TS segment would exceed the configured byte limit")]
    SegmentBytes,
    #[error("segment exceeds the published HLS target duration")]
    TargetDuration,
}

/// Retain only what readers need, dropping the recorder's duplicate
/// archive and raw moof/mdat buffers at the window boundary.
#[derive(Debug)]
pub(super) struct StoredSegment {
    pub(super) msn: u64,
    pub(super) discontinuity: bool,
    pub(super) start_ns: u64,
    pub(super) duration_ns: u64,
    pub(super) independent: bool,
    pub(super) parts: Vec<CmafPartMeta>,
    // DASH keeps full segments after the shorter LL-HLS PART window expires.
    pub(super) tracks: CmafTrackSpans,
    pub(super) bytes: Bytes,
    longest_playlist_ns: AtomicU64,
}

impl From<TransportSegment> for StoredSegment {
    fn from(segment: TransportSegment) -> Self {
        Self {
            msn: segment.msn,
            discontinuity: segment.discontinuity,
            start_ns: segment.start_ns,
            duration_ns: segment.duration_ns,
            independent: segment.independent,
            parts: Vec::new(),
            tracks: CmafTrackSpans::default(),
            bytes: segment.bytes,
            longest_playlist_ns: AtomicU64::new(0),
        }
    }
}

impl From<CmafSegment> for StoredSegment {
    fn from(seg: CmafSegment) -> Self {
        Self {
            msn: seg.msn,
            discontinuity: seg.discontinuity,
            start_ns: seg.start_ns,
            duration_ns: seg.duration_ns,
            independent: seg.independent,
            tracks: seg.parts.iter().map(|p| p.tracks).sum(),
            parts: seg.parts,
            bytes: seg.bytes,
            longest_playlist_ns: AtomicU64::new(0),
        }
    }
}

#[derive(Debug)]
pub(super) struct RemovedSegment {
    pub(super) bytes: Bytes,
    pub(super) subtitles: Option<(Bytes, Bytes, u64)>,
    until: Instant,
}

impl RemovedSegment {
    fn size(&self) -> usize {
        self.bytes.len()
            + self
                .subtitles
                .as_ref()
                .map_or(0, |(vtt, cmaf, _)| vtt.len() + cmaf.len())
    }
}

#[derive(Debug, Default)]
pub(super) struct Retention {
    pub(super) bytes: usize,
    removed: BTreeMap<u64, RemovedSegment>,
    presentation_until: Option<Instant>,
}

impl Retention {
    pub(super) fn reserve(&mut self, additional: usize) -> Result<(), WindowLimit> {
        if additional > MAX_WINDOW_BYTES.saturating_sub(self.bytes) {
            return Err(WindowLimit::Bytes);
        }
        self.bytes += additional;
        Ok(())
    }

    pub(super) fn removed(&self, msn: u64) -> Option<&RemovedSegment> {
        self.removed
            .get(&msn)
            .filter(|entry| Instant::now() < entry.until)
    }

    pub(super) fn expire(&mut self, now: Instant) {
        self.removed.retain(|_, entry| {
            if now < entry.until {
                return true;
            }
            self.bytes -= entry.size();
            false
        });
    }
}

// The M3U8 writer publishes six fractional digits. Check both the real
// media span and the exact microseconds exposed in EXTINF.
pub(super) fn hls_duration_ns(ns: u64) -> u64 {
    (ns.saturating_add(500) / 1_000).saturating_mul(1_000)
}

impl CmafWindow {
    pub(super) fn check_segment(&self, segment: &StoredSegment) -> Result<(), WindowLimit> {
        if self.segments.len() + self.retention.removed.len() >= MAX_WINDOW_SEGMENTS {
            return Err(WindowLimit::Segments);
        }
        if segment.parts.len() > MAX_WINDOW_PARTS {
            return Err(WindowLimit::Parts);
        }
        if self
            .latched_hls_target_duration
            .get()
            .is_some_and(|&target| {
                hls_duration_ns(segment.duration_ns).saturating_add(NS_PER_SECOND / 2)
                    / NS_PER_SECOND
                    > target
            })
        {
            return Err(WindowLimit::TargetDuration);
        }
        Ok(())
    }

    pub(super) fn check_part(&self) -> Result<(), WindowLimit> {
        if self.part_cache.len() >= MAX_WINDOW_PARTS {
            return Err(WindowLimit::Parts);
        }
        Ok(())
    }

    pub(super) fn record_playlist(&self, subtitle: bool) {
        let included = |s: &&StoredSegment| {
            !subtitle
                || self
                    .subtitles
                    .as_ref()
                    .is_some_and(|sub| sub.segments.contains_key(&s.msn))
        };
        let segments = self.segments.iter().filter(included);
        let duration = segments.clone().fold(0u64, |total, s| {
            let ns = if subtitle {
                s.duration_ns.max(1_000_000)
            } else {
                s.duration_ns
            };
            total.saturating_add(ns.max(hls_duration_ns(ns)))
        });
        let duration = if subtitle {
            duration
        } else {
            self.active_parts().fold(duration, |total, p| {
                total.saturating_add(p.duration_ns.max(hls_duration_ns(p.duration_ns)))
            })
        };
        // Concurrent HTTP readers hold a shared window lock. Removal under
        // its exclusive lock observes every completed publication.
        for segment in segments {
            segment
                .longest_playlist_ns
                .fetch_max(duration, Ordering::Relaxed);
        }
    }

    /// RFC 8216 §6.2.2. Startup may be short. Once published, removal
    /// requires three complete target durations to remain after *each* pop.
    pub(super) fn trim(&mut self, now: Instant) {
        let floor = self
            .latched_hls_target_duration
            .get()
            .copied()
            .unwrap_or(0)
            .saturating_mul(HLS_MIN_TARGETS * NS_PER_SECOND);
        let mut remaining = self.segments.iter().fold(0u64, |sum, s| {
            sum.saturating_add(s.duration_ns.min(hls_duration_ns(s.duration_ns)))
        });
        while self.segments.len() > self.window_segments {
            let front = self.segments.front().expect("window is over capacity");
            remaining =
                remaining.saturating_sub(front.duration_ns.min(hls_duration_ns(front.duration_ns)));
            if remaining < floor {
                break;
            }
            let old = self.segments.pop_front().expect("checked above");
            self.track_numbers.retire(old.tracks);
            self.discontinuity_sequence += u64::from(old.discontinuity);
            self.evicted_end_ms = super::dash_interval(
                old.start_ns,
                old.start_ns.saturating_add(old.duration_ns),
                self.evicted_end_ms,
                1,
            )
            .1;
            let longest = old.longest_playlist_ns.into_inner();
            let duration = old.duration_ns.max(hls_duration_ns(old.duration_ns));
            let subtitles = self
                .subtitles
                .as_mut()
                .and_then(|s| s.segments.remove(&old.msn));
            let entry = RemovedSegment {
                bytes: old.bytes,
                subtitles,
                until: now + Duration::from_nanos(longest.saturating_add(duration)),
            };
            if longest > 0 {
                self.retention.removed.insert(old.msn, entry);
            } else {
                self.retention.bytes -= entry.size();
            }
        }
    }

    /// Removing an entire presentation has a separate availability rule
    /// (§6.2.1). No later request can extend either monotonic deadline.
    pub(super) fn withdraw(&mut self, now: Instant) {
        let longest = self
            .segments
            .iter()
            .map(|s| s.longest_playlist_ns.load(Ordering::Relaxed))
            .max()
            .unwrap_or(0);
        if longest > 0 {
            self.retention.presentation_until = Some(now + Duration::from_nanos(longest));
        }
    }

    pub(in crate::sessions::cmaf_packager) fn asset_deadline(&self) -> Option<Instant> {
        self.retention
            .removed
            .values()
            .map(|s| s.until)
            .chain(self.retention.presentation_until)
            .max()
    }

    pub(in crate::sessions::cmaf_packager) fn owes_media(&self) -> bool {
        self.asset_deadline()
            .is_some_and(|deadline| deadline > Instant::now())
            || (!self.cursor.closed
                && self
                    .segments
                    .iter()
                    .any(|s| s.longest_playlist_ns.load(Ordering::Relaxed) != 0))
    }

    pub(in crate::sessions::cmaf_packager) fn expire_media(&mut self, now: Instant) {
        self.retention.expire(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sessions::cmaf_packager::window::tests::{audio_window, segment};

    #[test]
    fn a_window_at_capacity_fails_without_removing_an_advertised_segment() {
        let mut window = audio_window();
        let mut first = segment(0, 0, 500_000_000);
        first.bytes = Bytes::from_static(b"first");
        window.push_segment(first).unwrap();
        window.render_hls_media_playlist(100_000_000, 500_000_000, 1_000_000_000, "", "");
        let cursor = window.cursor;
        let mut next = segment(1, 500_000_000, 500_000_000);
        next.bytes = Bytes::from_static(b"next");
        window.retention.bytes = MAX_WINDOW_BYTES - next.bytes.len() + 1;
        assert_eq!(window.push_segment(next), Err(WindowLimit::Bytes));
        assert_eq!(window.cursor, cursor);
        assert_eq!(window.get_segment_bytes(0).unwrap().as_ref(), b"first");
        assert_eq!(
            window.push_segment(segment(1, 500_000_000, 2_000_000_000)),
            Err(WindowLimit::TargetDuration)
        );
        assert_eq!(window.cursor, cursor);
    }

    #[test]
    fn pathological_short_segments_stop_at_a_bounded_count() {
        let mut window = audio_window();
        window.render_hls_media_playlist(100_000_000, 500_000_000, 1_000_000_000, "", "");
        for msn in 0..MAX_WINDOW_SEGMENTS as u64 {
            window
                .push_segment(segment(msn, msn * 1_000, 1_000))
                .unwrap();
        }
        let next = MAX_WINDOW_SEGMENTS as u64;
        assert_eq!(
            window.push_segment(segment(next, next * 1_000, 1_000)),
            Err(WindowLimit::Segments)
        );
        assert_eq!(window.first_msn(), 0);
    }
}
