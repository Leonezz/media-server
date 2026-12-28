//! DTS and arrival indexes. These clocks normally advance in capture order.
//! Append the ordered part to shared leaves. Keep late timestamps separately
//! so a rollback never requires sorting or copying a published live prefix.
use std::collections::HashMap;

use imbl::OrdMap;

use crate::{FrameKind, SnapshotVec};

#[derive(Debug, Clone)]
pub(super) struct TimeIndex<T>(HashMap<FrameKind, Times<T>>);

impl<T> Default for TimeIndex<T> {
    fn default() -> Self {
        Self(HashMap::new())
    }
}

#[derive(Debug, Clone)]
struct Times<T> {
    ordered: SnapshotVec<(i64, T)>,
    late: OrdMap<i64, T>,
}

impl<T: Ord + Copy> TimeIndex<T> {
    pub(super) fn push(&mut self, kind: FrameKind, time: i64, id: T) {
        let times = self.0.entry(kind).or_insert_with(|| Times {
            ordered: SnapshotVec::default(),
            late: OrdMap::new(),
        });
        if let Some(&(last, _)) = times.ordered.last() {
            if time < last {
                times.late.entry(time).or_insert(id);
                return;
            }
            if time == last {
                return;
            }
        }
        times.ordered.push((time, id));
    }

    pub(super) fn span(&self) -> i64 {
        let media = self.0.iter().filter(|&(kind, _)| {
            matches!(
                kind,
                FrameKind::VideoKey | FrameKind::VideoDelta | FrameKind::Audio | FrameKind::Unit
            )
        });
        let first = media
            .clone()
            .flat_map(|(_, t)| {
                t.ordered
                    .first()
                    .map(|p| p.0)
                    .into_iter()
                    .chain(t.late.get_min().map(|p| p.0))
            })
            .min();
        let last = media
            .filter_map(|(_, t)| t.ordered.last().map(|p| p.0))
            .max();
        first.zip(last).map_or(0, |(a, b)| b.saturating_sub(a))
    }

    /// A keyframe can match a delta picture in another source. Ties use the
    /// first ID in capture order, including duplicates across the two sets.
    pub(super) fn nearest(&self, timestamp: i64, kind: Option<FrameKind>) -> Option<T> {
        use FrameKind::{VideoDelta, VideoKey};
        self.0
            .iter()
            .filter(|&(candidate, _)| match kind {
                Some(VideoKey | VideoDelta) => matches!(candidate, VideoKey | VideoDelta),
                Some(wanted) => *candidate == wanted,
                None => true,
            })
            .flat_map(|(_, times)| {
                let i = times.ordered.partition_point(|p| p.0 < timestamp);
                [
                    i.checked_sub(1)
                        .and_then(|prev| times.ordered.get(prev))
                        .copied(),
                    times.ordered.get(i).copied(),
                    times.late.get_prev(&timestamp).map(|(&t, &id)| (t, id)),
                    times.late.get_next(&timestamp).map(|(&t, &id)| (t, id)),
                ]
                .into_iter()
                .flatten()
            })
            .min_by_key(|&(time, id)| (time.abs_diff(timestamp), id))
            .map(|(_, id)| id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use FrameKind::{Audio, Config, VideoDelta, VideoKey};

    #[test]
    fn ordered_and_late_times_match_capture_order_across_snapshots() {
        let mut index = TimeIndex::default();
        assert_eq!(index.nearest(0, None), None);
        assert_eq!(index.span(), 0);
        let records = [
            (VideoKey, 12),
            (VideoDelta, 13),
            (Audio, 3),
            (VideoDelta, 18),
            (VideoDelta, 9),
            (Config, 9),
            (Audio, 7),
            (Audio, 7),
            (VideoDelta, 13),
            (VideoDelta, 9),
            (VideoDelta, -8),
            (VideoDelta, 23),
            (VideoKey, 16),
            (Audio, i64::MIN),
            (Audio, i64::MAX),
        ];
        let snapshots: Vec<_> = records
            .iter()
            .enumerate()
            .map(|(id, &(kind, t))| {
                index.push(kind, t, id);
                index.clone()
            })
            .collect();
        for (last, snapshot) in snapshots.iter().enumerate() {
            let prefix = &records[..=last];
            let start = prefix.iter().map(|p| p.1).min().unwrap();
            let end = prefix.iter().map(|p| p.1).max().unwrap();
            assert_eq!(snapshot.span(), end.saturating_sub(start));
            for at in (-12..30).chain([i64::MIN, i64::MAX]) {
                for kind in [
                    None,
                    Some(Audio),
                    Some(VideoKey),
                    Some(VideoDelta),
                    Some(Config),
                ] {
                    let expected = prefix
                        .iter()
                        .enumerate()
                        .filter(|&(_, &(k, _))| {
                            kind.is_none_or(|f| {
                                f == k
                                    || matches!(
                                        (f, k),
                                        (VideoKey, VideoDelta) | (VideoDelta, VideoKey)
                                    )
                            })
                        })
                        .min_by_key(|(_, p)| p.1.abs_diff(at))
                        .map(|p| p.0);
                    assert_eq!(
                        snapshot.nearest(at, kind),
                        expected,
                        "prefix {last}, {at}, {kind:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn config_and_script_at_zero_do_not_inflate_media_duration_summary() {
        let mut index = TimeIndex::default();
        index.push(FrameKind::Script, 0, 0u32);
        index.push(FrameKind::Config, 0, 1u32);
        index.push(FrameKind::VideoKey, 380_000_000, 2u32);
        index.push(FrameKind::Audio, 380_020_000, 3u32);
        index.push(FrameKind::VideoDelta, 385_000_000, 4u32);
        assert_eq!(index.span(), 5_000_000);

        let mut nav = crate::index::Navigation::default();
        nav.by_dts.push(FrameKind::Script, 0, crate::FrameId(0));
        nav.by_dts.push(FrameKind::Config, 0, crate::FrameId(1));
        nav.by_dts
            .push(FrameKind::VideoKey, 380_000_000, crate::FrameId(2));
        nav.by_dts
            .push(FrameKind::Audio, 380_020_000, crate::FrameId(3));
        nav.by_dts
            .push(FrameKind::VideoDelta, 385_000_000, crate::FrameId(4));
        let records = crate::Records::<()>::default();
        let summary = nav.summary(crate::InputFormat::UNKNOWN, 0, &records, None, false);
        assert_eq!(summary.duration_ms, 5_000);
        assert_eq!(summary.source_label(), "Unknown");
        let legacy = serde_json::to_value(summary).unwrap();
        assert_eq!(legacy["format"], "Unknown");
        assert!(legacy.get("live_source").is_none());
    }
}
