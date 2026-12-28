//! Output bumping for complete frames (Annex C and E.2.1).
//! Pixel ownership and presentation clocks stay with the caller. The decoded
//! picture buffer needs only POC, identities and the retained reference set.

use super::{
    DecodeError::{Invalid, Unsupported},
    Result,
};
use crate::{
    picture::{Picture, PictureTracker},
    slice::{Mmco, RefMarking},
    sps::Sps,
};

pub(super) struct Limits {
    capacity: usize,
    reorder: usize,
}

impl Limits {
    pub fn new(s: &Sps, count: usize) -> Result<Self> {
        let level_1b =
            s.level_idc == 11 && s.constraint_set3_flag && matches!(s.profile_idc, 66 | 77 | 88);
        let max_mbs = match s.level_idc {
            _ if level_1b => 396,
            9 | 10 => 396,
            11 => 900,
            12 | 13 | 20 => 2376,
            21 => 4752,
            22 | 30 => 8100,
            31 => 18000,
            32 => 20480,
            40 | 41 => 32768,
            42 => 34816,
            50 => 110400,
            51 | 52 => 184320,
            60..=62 => 696320,
            _ => return Err(Unsupported("level_idc")),
        };
        let max = (max_mbs / count).min(16) as u64;
        let (capacity, reorder) = if let Some(vui) = s
            .vui_parameters
            .as_ref()
            .and_then(|v| v.bitstream_restriction.as_ref())
        {
            (vui.max_dec_frame_buffering, vui.max_num_reorder_frames)
        } else {
            let no_reordering =
                s.constraint_set3_flag && matches!(s.profile_idc, 44 | 86 | 100 | 110 | 122 | 244);
            (max, if no_reordering { 0 } else { max })
        };
        if max == 0 || capacity > max || capacity < s.max_num_ref_frames || reorder > capacity {
            return Err(Invalid("decoded picture buffer limits"));
        }
        Ok(Self {
            capacity: (capacity as usize).max(1),
            reorder: reorder as usize,
        })
    }
}

#[derive(Default, Clone)]
pub(super) struct Output {
    // Earliest picture last, so bumping and draining do not move entries.
    pending: Vec<(i64, u32)>,
}

impl Output {
    pub fn drain(&mut self) -> Vec<u32> {
        self.pending.drain(..).rev().map(|(_, id)| id).collect()
    }

    pub fn push(
        &mut self,
        id: u32,
        picture: &Picture,
        tracker: &PictureTracker,
        limits: Limits,
        discard: bool,
        mut ready: Vec<u32>,
    ) -> Result<(Vec<u32>, Vec<u32>)> {
        let mut discarded = Vec::new();
        if discard {
            discarded = self.drain();
        } else if matches!(picture.marking.first(), RefMarking::Idr { .. })
            || matches!(picture.marking.first(),RefMarking::Adaptive(ops) if ops.contains(&Mmco::Reset))
        {
            ready.extend(self.drain());
        }
        if self.pending.iter().any(|&(_, other)| other == id) {
            return Err(Invalid("duplicate pending picture identity"));
        }
        let pos = self.pending.partition_point(|&(poc, _)| poc > picture.poc);
        self.pending.insert(pos, (picture.poc, id));
        self.bump(tracker, &limits, &mut ready);
        Ok((ready, discarded))
    }

    pub fn bump(&mut self, tracker: &PictureTracker, limits: &Limits, ready: &mut Vec<u32>) {
        while !self.pending.is_empty() {
            // Inferred references count towards DPB fullness but never
            // appear in the pending output queue.
            let shared = tracker
                .retained_references()
                .filter(|r| self.pending.iter().any(|(_, x)| *x == r.id))
                .count();
            let reference_only = tracker.reference_count() - shared;
            if self.pending.len() <= limits.reorder
                && self.pending.len() + reference_only <= limits.capacity
            {
                break;
            }
            if let Some((_, id)) = self.pending.pop() {
                ready.push(id);
            }
        }
    }
}
