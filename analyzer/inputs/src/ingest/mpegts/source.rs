//! Continuity and packet coordinates shared by file and live TS indexing.
use std::ops::Range;

use mpegts_formats::{
    M2TS_PACKET_LEN, PacketSliceRef, TS_204_PACKET_LEN, TS_PACKET_LEN, TsPacketStride,
};

use crate::{AnalyzerError, AnalyzerResult, PacketId, TrackId, ingest::IngestDraft};

/// A configuration previews the same epoch as its following sample. Only
/// a completely mapped sample commits the new continuity scope.
#[derive(Default)]
pub(super) struct Continuity {
    scope: Option<(TrackId, u16, Option<u64>)>,
    epoch: u64,
    // A configuration may already have announced the next epoch when
    // its first sample is rejected by the capture.
    next_floor: u64,
}

impl Continuity {
    pub(super) fn epoch_for(
        &self,
        track: TrackId,
        pid: u16,
        sequence: Option<u64>,
        after_discontinuity: bool,
    ) -> u64 {
        let epoch = match self.scope {
            None => sequence.unwrap_or(u64::from(after_discontinuity)),
            Some(scope) if scope == (track, pid, sequence) && !after_discontinuity => self.epoch,
            // A prior CC recovery may already have consumed the next manifest
            // number. Keep the local generation unique even in that case.
            Some(_) => self
                .epoch
                .saturating_add(1)
                .max(sequence.unwrap_or_default()),
        };
        epoch.max(self.next_floor)
    }

    pub(super) fn announce(
        &mut self,
        track: TrackId,
        pid: u16,
        sequence: Option<u64>,
        recovered: bool,
    ) -> u64 {
        self.next_floor = self.epoch_for(track, pid, sequence, recovered);
        self.next_floor
    }

    pub(super) fn gap(&mut self) {
        self.next_floor = self.next_floor.max(self.epoch.saturating_add(1));
    }

    pub(super) fn commit(
        &mut self,
        track: TrackId,
        pid: u16,
        sequence: Option<u64>,
        after_discontinuity: bool,
    ) -> (u64, bool) {
        let epoch = self.epoch_for(track, pid, sequence, after_discontinuity);
        let scope = (track, pid, sequence);
        let changed = self.scope != Some(scope) || after_discontinuity || self.epoch != epoch;
        self.next_floor = 0;
        self.scope = Some(scope);
        self.epoch = epoch;
        (epoch, changed)
    }
}

fn invalid_source() -> AnalyzerError {
    AnalyzerError::InvalidRange("Incomplete or inconsistent MPEG-TS packet mapping".into())
}

pub(super) struct PacketMap<'a> {
    seqs: &'a [u64],
    ids: &'a [PacketId],
}

impl<'a> PacketMap<'a> {
    pub(super) fn try_new(
        draft: &IngestDraft,
        seqs: &'a [u64],
        ids: &'a [PacketId],
    ) -> AnalyzerResult<Self> {
        if seqs.is_empty()
            || seqs.len() != ids.len()
            || !seqs.windows(2).all(|s| s[0] < s[1])
            || !ids.windows(2).all(|pair| pair[0].0 < pair[1].0)
        {
            return Err(invalid_source());
        }
        for &id in ids {
            Self::packet_start(draft, id)?;
        }
        Ok(Self { seqs, ids })
    }

    fn packet_start(draft: &IngestDraft, id: PacketId) -> AnalyzerResult<usize> {
        let packet = draft
            .packets
            .get(id.0 as usize)
            .filter(|p| p.id == id)
            .ok_or_else(invalid_source)?;
        let shift = match packet.byte_range.len() {
            TS_PACKET_LEN | TS_204_PACKET_LEN => 0,
            M2TS_PACKET_LEN => TsPacketStride::M2ts192.ts_offset(),
            _ => return Err(invalid_source()),
        };
        Ok(packet.byte_range.start + shift)
    }

    pub(super) fn packet(&self, slice: &PacketSliceRef) -> AnalyzerResult<PacketId> {
        self.seqs
            .binary_search(&slice.packet_seq)
            .ok()
            .and_then(|index| self.ids.get(index))
            .copied()
            .ok_or_else(invalid_source)
    }

    pub(super) fn ranges(
        &self,
        draft: &IngestDraft,
        slices: &[PacketSliceRef],
    ) -> AnalyzerResult<Vec<Range<usize>>> {
        let mut ranges = Vec::with_capacity(slices.len());
        let mut end = 0;
        for slice in slices {
            let id = self.packet(slice)?;
            if slice.byte_range.is_empty() || slice.byte_range.end > TS_PACKET_LEN {
                return Err(invalid_source());
            }
            let base = Self::packet_start(draft, id)?;
            let range = base + slice.byte_range.start..base + slice.byte_range.end;
            if range.start < end {
                return Err(invalid_source());
            }
            end = range.end;
            ranges.push(range);
        }
        Ok(ranges)
    }
}
