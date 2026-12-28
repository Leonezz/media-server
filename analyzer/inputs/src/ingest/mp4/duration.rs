//! Retain the fragment resolver's choices independently of media publication.
//! The packet IDs scope both declarations and uses to this capture, even when
//! logical byte offsets and numeric track IDs repeat across initializations.

use std::{num::NonZeroU32, ops::Range};

use imbl::HashMap;
use mp4_adapter::fragment::{DurationBinding, FragmentRowResult, SampleDuration};
use serde::Serialize;

use super::Mp4Records;
use crate::{FrameId, PacketId, SnapshotVec};

/// The selected declaration. All array indices are zero-based syntax indices.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Mp4DurationSource {
    Trun {
        moof: PacketId,
        traf: usize,
        run: usize,
        sample: usize,
    },
    Tfhd {
        moof: PacketId,
        traf: usize,
    },
    Trex {
        init: PacketId,
        trex: usize,
    },
}

/// Result of looking up a fragment duration declaration by published record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mp4DurationLookup {
    Declared(Mp4DurationSource),
    /// No fragment declaration, including flat samples and configurations.
    Unavailable,
    /// The resolver observed the sample, but its decision exceeded the budget.
    Omitted,
}

/// One observed layout row. A source with zero ticks is an explicit choice.
/// Only a retained row with no source establishes a missing duration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Mp4Duration {
    pub init: PacketId,
    pub moof: PacketId,
    pub moof_offset: u64,
    pub track_id: u32,
    pub traf: usize,
    pub run: usize,
    pub sample: usize,
    pub timescale: NonZeroU32,
    pub dts_ticks: Option<u64>,
    pub ticks: Option<u32>,
    pub source: Option<Mp4DurationSource>,
    pub file_offset: Option<u64>,
    pub size: Option<u32>,
    pub layout_error: Option<&'static str>,
    /// Linked only after the sample itself is indexed. Successful layout can
    /// still refer to a different resource or to absent or pending media.
    pub frame: Option<FrameId>,
}

// A compact run can describe a large number of failed samples without any
// mdat. Bound retention across the entire capture, not just per fragment.
const MAX_DURATION_ROWS: usize = 1_000_000;

/// Snapshot-local fragment evidence in observation order. All mutable links
/// use persistent collections so a later mdat cannot change older snapshots.
#[derive(Debug, Clone, Default)]
pub struct Mp4Durations {
    rows: SnapshotVec<Mp4Duration>,
    fragments: HashMap<PacketId, Range<usize>>,
    frames: HashMap<FrameId, usize>,
    // An explicit trun declaration can only be used by its own row.
    defaults: HashMap<Mp4DurationSource, SnapshotVec<usize>>,
    omitted: usize,
}

impl Mp4Durations {
    pub(super) fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Rows beyond the capture-wide evidence budget. When nonzero, a missing
    /// lookup or an empty reverse index cannot establish absence.
    pub fn omitted(&self) -> usize {
        self.omitted
    }

    pub fn rows(&self) -> impl ExactSizeIterator<Item = &Mp4Duration> {
        self.rows.iter()
    }

    pub fn fragment(&self, moof: PacketId) -> impl ExactSizeIterator<Item = &Mp4Duration> {
        self.rows
            .range(self.fragments.get(&moof).cloned().unwrap_or_default())
    }

    pub fn sample(&self, frame: FrameId) -> Option<&Mp4Duration> {
        self.rows.get(*self.frames.get(&frame)?)
    }

    /// Locate an original syntax row, independent of filtering or DTS order.
    pub fn row(
        &self,
        moof: PacketId,
        traf: usize,
        run: usize,
        sample: usize,
    ) -> Option<&Mp4Duration> {
        let mut range = self.fragments.get(&moof)?.clone();
        while !range.is_empty() {
            let mid = range.start + range.len() / 2;
            let row = &self.rows[mid];
            match (row.traf, row.run, row.sample).cmp(&(traf, run, sample)) {
                std::cmp::Ordering::Less => range.start = mid + 1,
                std::cmp::Ordering::Greater => range.end = mid,
                std::cmp::Ordering::Equal => return Some(row),
            }
        }
        None
    }

    /// All observed uses of this exact declaration, including failed layouts.
    pub fn uses(&self, source: Mp4DurationSource) -> impl Iterator<Item = &Mp4Duration> {
        let explicit = match source {
            Mp4DurationSource::Trun {
                moof,
                traf,
                run,
                sample,
            } => self
                .row(moof, traf, run, sample)
                .filter(|row| row.source == Some(source)),
            _ => None,
        };
        explicit.into_iter().chain(
            self.defaults
                .get(&source)
                .into_iter()
                .flatten()
                .map(|&i| &self.rows[i]),
        )
    }

    /// Indexed sample frames only, in the same syntax order as [Self::uses].
    pub fn users(&self, source: Mp4DurationSource) -> impl Iterator<Item = FrameId> + '_ {
        self.uses(source).filter_map(|row| row.frame)
    }

    pub(super) fn observe(
        &mut self,
        init: PacketId,
        moof: PacketId,
        binding: DurationBinding,
        layout: FragmentRowResult<'_>,
    ) {
        let DurationBinding {
            moof_offset,
            track_id,
            traf,
            run,
            sample,
            timescale,
            dts_ticks,
            duration,
            file_offset,
            size,
        } = binding;
        let source = match duration {
            SampleDuration::Sample(_) => Some(Mp4DurationSource::Trun {
                moof,
                traf,
                run,
                sample,
            }),
            SampleDuration::Fragment(_) => Some(Mp4DurationSource::Tfhd { moof, traf }),
            SampleDuration::Track { trex, .. } => Some(Mp4DurationSource::Trex { init, trex }),
            SampleDuration::Missing => None,
        };
        self.retain(
            Mp4Duration {
                init,
                moof,
                moof_offset,
                track_id,
                traf,
                run,
                sample,
                timescale,
                dts_ticks,
                ticks: duration.ticks(),
                source,
                file_offset,
                size,
                layout_error: layout.err().map(|issue| issue.reason),
                frame: None,
            },
            MAX_DURATION_ROWS,
        );
    }

    fn retain(&mut self, row: Mp4Duration, limit: usize) {
        let i = self.rows.len();
        if i >= limit {
            self.omitted = self.omitted.saturating_add(1);
            return;
        }
        // A single synchronous layout walk emits a contiguous range per moof.
        self.fragments.entry(row.moof).or_insert(i..i).end = i + 1;
        if let Some(source @ (Mp4DurationSource::Tfhd { .. } | Mp4DurationSource::Trex { .. })) =
            row.source
        {
            self.defaults.entry(source).or_default().push(i);
        }
        self.rows.push(row);
    }
}

impl Mp4Records {
    pub(super) fn publish_duration(&mut self, moof: PacketId, source_row: usize, frame: FrameId) {
        let index = &mut self.durations;
        if let Some(range) = index.fragments.get(&moof)
            && source_row < range.len()
        {
            let i = range.start + source_row;
            index.rows[i].frame = Some(frame);
            index.frames.insert(frame, i);
        } else if index.omitted != 0 {
            // The resolver observes every published fragment sample in syntax
            // order. The budget retains a prefix of those rows, independently
            // of mdat order. Never allocate a second index for the rest.
            self.frames
                .get_mut(&frame)
                .expect("just published")
                .duration_omitted = true;
        }
    }

    pub(super) fn duration_source(&self, frame: FrameId) -> Mp4DurationLookup {
        if let Some(row) = self.durations.sample(frame) {
            row.source
                .map_or(Mp4DurationLookup::Unavailable, Mp4DurationLookup::Declared)
        } else if self.frames.get(&frame).is_some_and(|r| r.duration_omitted) {
            Mp4DurationLookup::Omitted
        } else {
            Mp4DurationLookup::Unavailable
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Inputs, Movie, index::BuiltinSession};

    #[test]
    fn a_cutoff_inside_a_fragment_never_reassigns_a_late_frame_or_invents_a_default() {
        let bytes = include_bytes!("../../../../decode/tests/audio.mp4").as_slice();
        let session = Inputs::from_bytes("audio.mp4", bytes.into(), None).unwrap();
        let mut records = session.builtin().unwrap().container_configs.mp4.clone();
        let mut samples = session
            .frames
            .iter()
            .filter_map(|f| session.mp4_record(f.id)?.clock().map(|_| f.id));
        let omitted = samples.next().unwrap();
        let next_fragment = samples.next().unwrap();
        let retained = samples.next().unwrap();
        let flat = samples.next().unwrap();
        let config = session
            .frames
            .iter()
            .find(|f| f.kind == crate::FrameKind::Config)
            .unwrap()
            .id;
        let index = &mut records.durations;
        let init = PacketId(0);
        let moof = PacketId(1);
        let source = Mp4DurationSource::Trex { init, trex: 0 };
        let row = Mp4Duration {
            init,
            moof,
            moof_offset: 40,
            track_id: 1,
            traf: 0,
            run: 0,
            sample: 0,
            timescale: NonZeroU32::MIN,
            dts_ticks: Some(0),
            ticks: Some(0),
            source: Some(source),
            file_offset: Some(64),
            size: Some(4),
            layout_error: None,
            frame: None,
        };
        index.retain(row, 1);
        index.retain(Mp4Duration { sample: 1, ..row }, 1);
        index.retain(
            Mp4Duration {
                moof: PacketId(3),
                ..row
            },
            1,
        );
        let before = records.clone();
        records.publish_duration(moof, 1, omitted);
        records.publish_duration(PacketId(3), 0, next_fragment);
        records.publish_duration(moof, 0, retained);
        let index = &records.durations;
        assert_eq!(index.omitted(), 2);
        assert_eq!(index.fragment(moof).len(), 1);
        assert_eq!(index.fragment(PacketId(3)).len(), 0);
        assert!(index.row(moof, 0, 0, 1).is_none());
        for id in [omitted, next_fragment] {
            assert!(index.sample(id).is_none());
            assert_eq!(before.duration_source(id), Mp4DurationLookup::Unavailable);
            assert_eq!(records.duration_source(id), Mp4DurationLookup::Omitted);
        }
        for id in [config, flat] {
            assert_eq!(records.duration_source(id), Mp4DurationLookup::Unavailable);
        }
        assert_eq!(index.users(source).collect::<Vec<_>>(), [retained]);
        assert_eq!(index.sample(retained).unwrap().ticks, Some(0));
        assert_eq!(
            records.duration_source(retained),
            Mp4DurationLookup::Declared(source)
        );
    }
}
