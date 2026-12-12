//! Bounded per-track WireTap references for primary packets and RTX repairs.
use std::{collections::VecDeque, time::Instant};

use client_utils::tap::{TapEvent, TapQosEvent, TapUnitId, WireTap};
use smallvec::SmallVec;

const LINEAGE_RING_CAPACITY: usize = 64;

struct LineageBucket {
    rtp_ts: u32,
    units: SmallVec<[TapUnitId; 4]>,
    missing_fragments: u16,
}

#[derive(Default)]
pub(super) struct TrackLineageRing {
    last_seq: Option<u16>,
    buckets: VecDeque<LineageBucket>,
}

impl TrackLineageRing {
    pub(super) fn record_primary_packet(
        &mut self,
        track_key: u64,
        seq: u16,
        rtp_ts: u32,
        unit_id: TapUnitId,
        now: Instant,
        tap: &mut impl WireTap,
    ) {
        let mut gap_delta = 0;
        if let Some(prev) = self.last_seq {
            let expected = prev.wrapping_add(1);
            let diff = seq.wrapping_sub(expected);
            if diff > 0 && diff < 0x8000 {
                gap_delta = diff;
                tap.on_event(
                    now,
                    TapEvent::Qos(TapQosEvent::SequenceGap {
                        track_key,
                        expected_seq: u64::from(expected),
                        actual_seq: u64::from(seq),
                    }),
                );
            }
        }
        self.last_seq = Some(seq);
        self.insert_unit(rtp_ts, unit_id, gap_delta);
    }

    pub(super) fn record_rtx_repaired_unit(&mut self, rtp_ts: u32, unit_id: TapUnitId) {
        if let Some(bucket) = self.buckets.iter_mut().rev().find(|b| b.rtp_ts == rtp_ts) {
            bucket.units.push(unit_id);
            bucket.missing_fragments = bucket.missing_fragments.saturating_sub(1);
            return;
        }
        self.insert_unit(rtp_ts, unit_id, 0);
    }

    fn insert_unit(&mut self, rtp_ts: u32, unit_id: TapUnitId, gap_delta: u16) {
        if let Some(bucket) = self.buckets.iter_mut().rev().find(|b| b.rtp_ts == rtp_ts) {
            bucket.units.push(unit_id);
            bucket.missing_fragments = bucket.missing_fragments.saturating_add(gap_delta);
            return;
        }
        if self.buckets.len() >= LINEAGE_RING_CAPACITY {
            self.buckets.pop_front();
        }
        let mut units = SmallVec::new();
        units.push(unit_id);
        self.buckets.push_back(LineageBucket {
            rtp_ts,
            units,
            missing_fragments: gap_delta,
        });
    }

    /// A config derived from the first packet shares its source with the coded
    /// frame. Only the latter consumes the complete timestamp bucket.
    pub(super) fn for_frame(
        &mut self,
        rtp_ts: Option<u32>,
        config: bool,
    ) -> (SmallVec<[TapUnitId; 4]>, u16) {
        let Some(pos) = rtp_ts.and_then(|ts| self.buckets.iter().position(|b| b.rtp_ts == ts))
        else {
            return (SmallVec::new(), 0);
        };
        if config {
            let units = self.buckets[pos]
                .units
                .first()
                .copied()
                .into_iter()
                .collect();
            return (units, 0);
        }
        let bucket = self.buckets.remove(pos).expect("located timestamp");
        (bucket.units, bucket.missing_fragments)
    }
}
